//! Multi-round PowerMCP Assistant client with signed principal headers and evidence guardrails.
//!
//! Ported from `PowerMcpAssistantClient.cs` and its partial files:
//! - `PowerMcpAssistantClient.ConversationContext.cs` -> `conversation.rs`
//! - `PowerMcpAssistantClient.StoredContext.cs` -> `AssistantContextStore` + restore/persist
//! - `PowerMcpAssistantClient.AddressLookup.cs` -> `evidence_helpers.rs`
//! - `PowerMcpAssistantClient.VerifiedSourceCatalogue.cs` -> `evidence_helpers.rs`
//! - `PowerMcpAssistantClient.PowerStatus.cs` -> `evidence_helpers.rs`

pub mod conversation;
pub mod evidence_helpers;
#[cfg(test)]
mod tests;
pub mod transport;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Europe::Kyiv;
use dtek_core::proxy::ProviderProxy;
use parking_lot::Mutex as SyncMutex;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::AssistantError;
use crate::evidence::AssistantReplyEvidence;
use crate::http_util::{build_direct_http_client, read_bounded_bytes};
use crate::models::{
    system_clock, text_only_reply, AssistantAddressCandidate, AssistantAddressChoices,
    AssistantAddressReply, AssistantClock, AssistantGroupCandidate, AssistantStoredContext,
    OpenAiAssistantOptions,
};
use crate::operator_contacts::AssistantOperatorContacts;
use crate::presentation::AssistantDataPresentation;
use crate::regex_util::truncate_chars;
use crate::requested_day::AssistantRequestedDay;

use self::conversation::{
    apply_selected_source, build_active_address_context, build_address_context,
    build_address_origin_context, build_chosen_address_context, build_continuing_address_context,
    build_group_context, build_pending_selection_context, build_selected_source_context,
    build_source_catalogue_context, build_system_prompt, contact_has_explicit_location,
    is_address_continuation, is_building_statistics_request, is_mixed_statistics_request,
    is_new_group_choice, is_own_address_statistics_request, is_short_address_continuation,
    is_source_continuation, limit_requested_tool_result, limit_tool_result,
    normalize_tool_arguments, remember_resolved_location,
};
use self::evidence_helpers::{
    build_address_suggestions, build_location_choices, has_published_group, read_address_candidate,
    read_group_candidate, region_choices_for, remember_address_candidates,
    remember_schedule_evidence, remember_selected_source, remember_source_catalogue,
    remember_verified_address_source, requests_select_only_group, try_build_address_lookup_reply,
    try_tool_data, try_verified_power_status_reply, try_verified_schedule_reply, ScheduleEvidence,
    REGION_CHOICES,
};
use self::transport::{is_scoped_building_statistics, McpConnection, MAX_RESPONSE_BYTES};

pub use self::conversation::select_tool_reasoning_effort;
pub use self::transport::create_principal_headers;

const MAX_SESSIONS: usize = 256;
const UNAVAILABLE_REPLY: &str = "Помічник зараз не може перевірити дані. Спробуйте трохи пізніше або натисніть «Головне меню», щоб відкрити свої адреси.";
const BUSY_REPLY: &str = "Помічник зайнятий. Спробуйте за хвилину.";
const ACCESS_DENIED_REPLY: &str = "Доступ до даних помічника зараз недоступний. Натисніть «Головне меню», щоб відкрити «Адреси», або зверніться до адміністратора.";

/// Boxed future helper for object-safe async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Durable structured context store (`assistant-conversation-context.db`).
/// Never stores schedules, tool payloads, prose history, credentials, or access permissions.
pub trait AssistantContextStore: Send + Sync {
    fn load<'a>(
        &'a self,
        path: &'a Path,
        user_id: i64,
        scope: &'a str,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Option<AssistantStoredContext>, AssistantError>>;

    fn save<'a>(
        &'a self,
        path: &'a Path,
        user_id: i64,
        value: &'a AssistantStoredContext,
        retention: Duration,
    ) -> BoxFuture<'a, Result<(), AssistantError>>;

    fn delete<'a>(
        &'a self,
        path: &'a Path,
        user_id: i64,
    ) -> BoxFuture<'a, Result<(), AssistantError>>;
}

/// Optional callback invoked when `search_addresses` returns an uncached exact catalog street.
pub trait StreetWarmer: Send + Sync {
    fn warm_street<'a>(
        &'a self,
        source_id: &'a str,
        settlement: &'a str,
        street: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<bool, AssistantError>>;
}

impl AssistantContextStore for dtek_storage::AssistantConversationContextStore {
    fn load<'a>(
        &'a self,
        path: &'a Path,
        user_id: i64,
        scope: &'a str,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Option<AssistantStoredContext>, AssistantError>> {
        let path = path.to_path_buf();
        let scope = scope.to_owned();
        Box::pin(async move {
            dtek_storage::AssistantConversationContextStore::load(&path, user_id, &scope, now)
                .await
                .map_err(|e| AssistantError::StorageUnavailable(e.to_string()))
        })
    }

    fn save<'a>(
        &'a self,
        path: &'a Path,
        user_id: i64,
        value: &'a AssistantStoredContext,
        retention: Duration,
    ) -> BoxFuture<'a, Result<(), AssistantError>> {
        let path = path.to_path_buf();
        let value = value.clone();
        let chrono_retention =
            chrono::Duration::from_std(retention).unwrap_or_else(|_| chrono::Duration::hours(24));
        Box::pin(async move {
            dtek_storage::AssistantConversationContextStore::save(
                &path,
                user_id,
                value,
                chrono_retention,
            )
            .await
            .map_err(|e| AssistantError::StorageUnavailable(e.to_string()))
        })
    }

    fn delete<'a>(
        &'a self,
        path: &'a Path,
        user_id: i64,
    ) -> BoxFuture<'a, Result<(), AssistantError>> {
        let path = path.to_path_buf();
        Box::pin(async move {
            dtek_storage::AssistantConversationContextStore::delete(&path, user_id)
                .await
                .map_err(|e| AssistantError::StorageUnavailable(e.to_string()))
        })
    }
}

/// Default no-op store used when durable context storage is not configured.
#[derive(Debug, Default)]
pub struct NoopAssistantContextStore;

impl AssistantContextStore for NoopAssistantContextStore {
    fn load<'a>(
        &'a self,
        _path: &'a Path,
        _user_id: i64,
        _scope: &'a str,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Option<AssistantStoredContext>, AssistantError>> {
        Box::pin(async { Ok(None) })
    }

    fn save<'a>(
        &'a self,
        _path: &'a Path,
        _user_id: i64,
        _value: &'a AssistantStoredContext,
        _retention: Duration,
    ) -> BoxFuture<'a, Result<(), AssistantError>> {
        Box::pin(async { Ok(()) })
    }

    fn delete<'a>(
        &'a self,
        _path: &'a Path,
        _user_id: i64,
    ) -> BoxFuture<'a, Result<(), AssistantError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Request parameters for `PowerMcpAssistantClient::reply_with_address`.
pub struct AssistantReplyRequest {
    pub user_id: i64,
    pub is_admin: bool,
    pub question: String,
    pub cancel: CancellationToken,
    pub chosen_address: Option<AssistantAddressCandidate>,
    pub warm_street: Option<Arc<dyn StreetWarmer>>,
}

impl AssistantReplyRequest {
    pub fn new(
        user_id: i64,
        is_admin: bool,
        question: impl Into<String>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            user_id,
            is_admin,
            question: question.into(),
            cancel,
            chosen_address: None,
            warm_street: None,
        }
    }

    pub fn with_chosen_address(mut self, address: Option<AssistantAddressCandidate>) -> Self {
        self.chosen_address = address;
        self
    }

    pub fn with_street_warmer(mut self, warmer: Option<Arc<dyn StreetWarmer>>) -> Self {
        self.warm_street = warmer;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedSource {
    pub(crate) source_id: Option<String>,
    pub(crate) label: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Conversation {
    pub(crate) messages: Vec<Value>,
    pub(crate) scope: Option<String>,
    pub(crate) last_used: DateTime<Utc>,
    pub(crate) selected_source: Option<SelectedSource>,
    pub(crate) source_catalogue: HashMap<String, String>,
    pub(crate) address_candidates: Vec<AssistantAddressCandidate>,
    pub(crate) address_origin: bool,
    pub(crate) selected_group: Option<AssistantGroupCandidate>,
    pub(crate) active_address: Option<AssistantAddressCandidate>,
    pub(crate) requested_day: Option<AssistantRequestedDay>,
    pub(crate) schedule_intent: bool,
    pub(crate) power_status_intent: bool,
    pub(crate) pending_group: Option<String>,
    pub(crate) pending_address_query: Option<String>,
    pub(crate) owned_subscription_id: Option<i64>,
    pub(crate) context_path: Option<PathBuf>,
    pub(crate) aggregate_intent: bool,
    pub(crate) own_address_aggregate_intent: bool,
}

impl Conversation {
    fn new(now: DateTime<Utc>) -> Self {
        Self {
            messages: Vec::new(),
            scope: None,
            last_used: now,
            selected_source: None,
            source_catalogue: HashMap::new(),
            address_candidates: Vec::new(),
            address_origin: false,
            selected_group: None,
            active_address: None,
            requested_day: None,
            schedule_intent: false,
            power_status_intent: false,
            pending_group: None,
            pending_address_query: None,
            owned_subscription_id: None,
            context_path: None,
            aggregate_intent: false,
            own_address_aggregate_intent: false,
        }
    }

    fn record_exchange(&mut self, question: &str, answer: &str, options: &OpenAiAssistantOptions) {
        // The request is already bounded by reply_with_address.
        self.messages
            .push(json!({ "role": "user", "content": question }));
        self.messages
            .push(json!({ "role": "assistant", "content": answer }));
        let limit = (options.open_ai_assistant_history_turns.clamp(0, 8) as usize) * 2;
        self.messages
            .drain(..self.messages.len().saturating_sub(limit));
        if limit == 0 {
            self.clear_structured_state();
        }
    }

    fn clarification_reply(
        &mut self,
        turn: &TurnContext<'_>,
        (text, choices): (String, AssistantAddressChoices),
    ) -> AssistantAddressReply {
        self.record_exchange(&turn.request.question, &text, turn.options);
        AssistantAddressReply {
            text,
            address: None,
            group: None,
            choices: (!choices.options.is_empty()).then_some(choices),
            clear_previous_actions: true,
        }
    }

    fn reset(&mut self) {
        self.messages.clear();
        self.clear_structured_state();
    }

    fn clear_structured_state(&mut self) {
        self.selected_source = None;
        self.source_catalogue.clear();
        self.address_candidates.clear();
        self.address_origin = false;
        self.active_address = None;
        self.requested_day = None;
        self.schedule_intent = false;
        self.power_status_intent = false;
        self.pending_group = None;
        self.pending_address_query = None;
        self.owned_subscription_id = None;
        self.aggregate_intent = false;
        self.own_address_aggregate_intent = false;
        self.selected_group = None;
    }
}

struct SessionEntry {
    gate: Arc<AsyncMutex<Conversation>>,
    meta: SyncMutex<SessionMeta>,
}

struct SessionMeta {
    last_used: DateTime<Utc>,
    active_requests: usize,
}

struct ClientInner {
    openai_http: reqwest::Client,
    mcp_http: reqwest::Client,
    clock: Arc<dyn AssistantClock>,
    context_store: Arc<dyn AssistantContextStore>,
    sessions: SyncMutex<HashMap<i64, Arc<SessionEntry>>>,
    #[cfg(test)]
    allow_test_http_loopback: bool,
}

struct TurnContext<'a> {
    options: &'a OpenAiAssistantOptions,
    request: AssistantReplyRequest,
    open_ai_uri: Url,
    mcp_uri: Url,
    now: DateTime<Utc>,
    history_ttl: Duration,
    structured_ttl: Duration,
    context_path: Option<PathBuf>,
    deadline: CancellationToken,
}

struct IntentFlags {
    today_date: NaiveDate,
    technical_request: bool,
    contact_request: bool,
    explicit_contact_location: bool,
    explicit_action_change: bool,
    previous_action_selection: String,
    previous_day: Option<AssistantRequestedDay>,
    previous_schedule_intent: bool,
    previous_power_intent: bool,
    aggregate_request: bool,
    own_address_count: bool,
    public_building_stats: bool,
    mixed_statistics_request: bool,
    continuing_address: bool,
    new_group_choice: bool,
}

/// Executes read-only PowerMCP tools with the signed identity of the authenticated Telegram sender.
#[derive(Clone)]
pub struct PowerMcpAssistantClient {
    inner: Arc<ClientInner>,
}

impl PowerMcpAssistantClient {
    /// Creates a client using direct HTTP for OpenAI and `ProviderProxy` (no redirects, fail-closed)
    /// for PowerMCP, with the system UTC clock and SQLite `AssistantConversationContextStore`.
    pub fn new() -> Result<Self, AssistantError> {
        Self::from_provider_proxy(
            system_clock(),
            Arc::new(dtek_storage::AssistantConversationContextStore),
        )
    }

    /// Creates a production client where OpenAI bypasses `ProviderProxy` (direct HTTP, no redirects)
    /// and PowerMCP routes fail-closed through `dtek_core::proxy::ProviderProxy` (no redirects).
    pub fn from_provider_proxy(
        clock: Arc<dyn AssistantClock>,
        context_store: Arc<dyn AssistantContextStore>,
    ) -> Result<Self, AssistantError> {
        let openai_http = build_direct_http_client()?;
        let mcp_http = ProviderProxy::create_reqwest_builder(false)
            .map_err(|e| AssistantError::HttpClient(e.to_string()))?
            .build()
            .map_err(|e| AssistantError::HttpClient(e.to_string()))?;
        Ok(Self::with_clients(
            openai_http,
            mcp_http,
            clock,
            context_store,
        ))
    }

    pub fn with_clients(
        openai_http: reqwest::Client,
        mcp_http: reqwest::Client,
        clock: Arc<dyn AssistantClock>,
        context_store: Arc<dyn AssistantContextStore>,
    ) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                openai_http,
                mcp_http,
                clock,
                context_store,
                sessions: SyncMutex::new(HashMap::new()),
                #[cfg(test)]
                allow_test_http_loopback: false,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_wiremock_tests(
        clock: Arc<dyn AssistantClock>,
        context_store: Arc<dyn AssistantContextStore>,
    ) -> Result<Self, AssistantError> {
        let openai_http = build_direct_http_client()?;
        let mcp_http = build_direct_http_client()?;
        Ok(Self {
            inner: Arc::new(ClientInner {
                openai_http,
                mcp_http,
                clock,
                context_store,
                sessions: SyncMutex::new(HashMap::new()),
                allow_test_http_loopback: true,
            }),
        })
    }

    /// Computes the durable structured-context SQLite database path when enabled.
    pub fn context_path_for(options: &OpenAiAssistantOptions) -> Option<PathBuf> {
        if options.open_ai_assistant_structured_context_hours <= 0
            || options.open_ai_assistant_history_turns <= 0
        {
            return None;
        }
        let base = if options.data_directory.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            options.data_directory.clone()
        };
        Some(base.join("assistant-conversation-context.db"))
    }

    /// Clears both in-memory conversation state and durable structured context for `user_id`.
    pub async fn reset(
        &self,
        user_id: i64,
        cancel: CancellationToken,
        options: Option<&OpenAiAssistantOptions>,
    ) -> Result<(), AssistantError> {
        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }
        let entry = {
            let sessions = self.inner.sessions.lock();
            if let Some(e) = sessions.get(&user_id) {
                e.meta.lock().active_requests += 1;
                Some(Arc::clone(e))
            } else {
                None
            }
        };

        let Some(entry) = entry else {
            if let Some(path) = options.and_then(Self::context_path_for) {
                self.delete_stored_context(&path, user_id, &cancel).await?;
            }
            return Ok(());
        };

        let _active_guard = ActiveRequestGuard {
            entry: Arc::clone(&entry),
            clock: Arc::clone(&self.inner.clock),
            update_last_used: false,
        };

        let mut session = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AssistantError::Cancelled),
            guard = entry.gate.lock() => guard,
        };
        session.reset();
        let now = self.inner.clock.utc_now();
        session.last_used = now;
        entry.meta.lock().last_used = now;

        let context_path = match options {
            Some(opts) => Self::context_path_for(opts),
            None => session.context_path.clone(),
        };
        drop(session);

        if let Some(path) = context_path {
            self.delete_stored_context(&path, user_id, &cancel).await?;
        }
        Ok(())
    }

    pub async fn reply(
        &self,
        options: &OpenAiAssistantOptions,
        telegram_user_id: i64,
        is_admin: bool,
        question: &str,
        cancel: CancellationToken,
    ) -> Result<String, AssistantError> {
        let req = AssistantReplyRequest::new(telegram_user_id, is_admin, question, cancel);
        let reply = self.reply_with_address(options, req).await?;
        Ok(reply.text)
    }

    pub async fn reply_with_address(
        &self,
        options: &OpenAiAssistantOptions,
        mut request: AssistantReplyRequest,
    ) -> Result<AssistantAddressReply, AssistantError> {
        if request.cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }
        let max_input = options.open_ai_assistant_max_input_chars.clamp(80, 4000) as usize;
        if request.question.chars().count() > max_input {
            request.question = truncate_chars(&request.question, max_input).to_owned();
        }

        let open_ai_uri = self.validate_endpoint(&options.open_ai_chat_completions_url);
        let mcp_uri = self.validate_endpoint(&options.power_mcp_url);
        if !options.open_ai_enabled
            || !options.open_ai_assistant_enabled
            || request.user_id <= 0
            || request.user_id >= (1i64 << 52)
            || options.open_ai_api_key.trim().is_empty()
            || options.open_ai_model.trim().is_empty()
            || open_ai_uri.is_none()
            || mcp_uri.is_none()
            || options.power_mcp_token.trim().is_empty()
        {
            return Ok(text_only_reply(UNAVAILABLE_REPLY));
        }
        let (Some(open_ai_uri), Some(mcp_uri)) = (open_ai_uri, mcp_uri) else {
            return Ok(text_only_reply(UNAVAILABLE_REPLY));
        };

        let now = self.inner.clock.utc_now();
        let history_ttl = Duration::from_secs(
            u64::from(options.open_ai_assistant_history_minutes.clamp(1, 60) as u32) * 60,
        );
        let structured_ttl = Duration::from_secs(
            u64::from(
                options
                    .open_ai_assistant_structured_context_hours
                    .clamp(1, 168) as u32,
            ) * 3600,
        );
        let context_path = Self::context_path_for(options);
        let session_ttl = if context_path.is_some() {
            structured_ttl
        } else {
            history_ttl
        };

        let entry = {
            let mut sessions = self.inner.sessions.lock();
            sessions.retain(|_, v| {
                let m = v.meta.lock();
                if m.active_requests > 0 {
                    return true;
                }
                let elapsed = (now - m.last_used).to_std().unwrap_or(Duration::ZERO);
                elapsed <= session_ttl
            });
            if let Some(existing) = sessions.get(&request.user_id) {
                existing.meta.lock().active_requests += 1;
                Arc::clone(existing)
            } else {
                if sessions.len() >= MAX_SESSIONS {
                    let oldest_key = sessions
                        .iter()
                        .filter_map(|(&k, v)| {
                            let m = v.meta.lock();
                            (m.active_requests == 0).then_some((k, m.last_used))
                        })
                        .min_by_key(|&(_, ts)| ts)
                        .map(|(k, _)| k);
                    let Some(evict_key) = oldest_key else {
                        return Ok(text_only_reply(BUSY_REPLY));
                    };
                    sessions.remove(&evict_key);
                }
                let fresh = Arc::new(SessionEntry {
                    gate: Arc::new(AsyncMutex::new(Conversation::new(now))),
                    meta: SyncMutex::new(SessionMeta {
                        last_used: now,
                        active_requests: 1,
                    }),
                });
                sessions.insert(request.user_id, Arc::clone(&fresh));
                fresh
            }
        };

        let _active_guard = ActiveRequestGuard {
            entry: Arc::clone(&entry),
            clock: Arc::clone(&self.inner.clock),
            update_last_used: true,
        };

        let deadline_budget =
            Duration::from_secs(options.open_ai_timeout_seconds.clamp(10, 180) as u64);
        let deadline = request.cancel.child_token();
        let timer_cancel = deadline.clone();
        let _timeout_guard = AbortHandleGuard(tokio::spawn(async move {
            tokio::time::sleep(deadline_budget).await;
            timer_cancel.cancel();
        }));

        let turn = TurnContext {
            options,
            request,
            open_ai_uri,
            mcp_uri,
            now,
            history_ttl,
            structured_ttl,
            context_path,
            deadline,
        };
        self.run_turn(&entry, turn).await
    }

    async fn run_turn(
        &self,
        entry: &Arc<SessionEntry>,
        turn: TurnContext<'_>,
    ) -> Result<AssistantAddressReply, AssistantError> {
        let mut session = tokio::select! {
            biased;
            () = turn.deadline.cancelled() => {
                if turn.request.cancel.is_cancelled() {
                    return Err(AssistantError::Cancelled);
                }
                return Ok(text_only_reply(UNAVAILABLE_REPLY));
            }
            guard = entry.gate.lock() => guard,
        };

        let scope = compute_scope_hash(
            turn.request.is_admin,
            &turn.mcp_uri,
            &turn.options.power_mcp_token,
            &turn.options.open_ai_model,
            &turn.open_ai_uri,
            &turn.options.open_ai_api_key,
        );

        let elapsed = (turn.now - session.last_used)
            .to_std()
            .unwrap_or(Duration::ZERO);
        let session_ttl = if turn.context_path.is_some() {
            turn.structured_ttl
        } else {
            turn.history_ttl
        };

        if session.scope.as_deref() != Some(scope.as_str())
            || session.context_path != turn.context_path
            || turn.options.open_ai_assistant_history_turns <= 0
        {
            session.reset();
            session.context_path = turn.context_path.clone();
            if let Some(ref path) = turn.context_path {
                if let Err(err) = self
                    .restore_stored_context(
                        &mut session,
                        path,
                        turn.request.user_id,
                        &scope,
                        turn.now,
                        &turn.deadline,
                    )
                    .await
                {
                    if matches!(err, AssistantError::Cancelled)
                        && turn.request.cancel.is_cancelled()
                    {
                        return Err(AssistantError::Cancelled);
                    }
                }
            }
        } else if elapsed > session_ttl {
            session.reset();
        } else if elapsed > turn.history_ttl {
            session.messages.clear();
        }
        session.scope = Some(scope);

        let flags = prepare_session_intents(&mut session, &turn);

        let mut mcp = McpConnection::new(
            self.inner.mcp_http.clone(),
            turn.mcp_uri.clone(),
            turn.options.power_mcp_token.trim().to_owned(),
            turn.request.user_id,
            turn.request.is_admin,
            Duration::from_secs(turn.options.power_mcp_timeout_seconds.clamp(3, 60) as u64),
            Duration::from_secs(
                turn.options
                    .power_mcp_statistics_timeout_seconds
                    .clamp(3, 60) as u64,
            ),
        );

        let turn_result = self
            .execute_mcp_and_model_rounds(&mut session, &mut mcp, &turn, &flags)
            .await;

        mcp.close().await;

        let final_outcome = match turn_result {
            Ok(reply) => Ok(reply),
            Err(AssistantError::Cancelled) if turn.request.cancel.is_cancelled() => {
                Err(AssistantError::Cancelled)
            }
            Err(AssistantError::McpAccessDenied) => {
                session.reset();
                if let Some(ref path) = turn.context_path {
                    let _ = self
                        .delete_stored_context(path, turn.request.user_id, &turn.request.cancel)
                        .await;
                }
                tracing::warn!(
                    role = if turn.request.is_admin {
                        "admin"
                    } else {
                        "user"
                    },
                    "Power assistant access denied."
                );
                Ok(AssistantAddressReply {
                    text: ACCESS_DENIED_REPLY.to_owned(),
                    address: None,
                    group: None,
                    choices: None,
                    clear_previous_actions: true,
                })
            }
            Err(err) => {
                tracing::warn!(
                    failure = ?std::mem::discriminant(&err),
                    "Power assistant unavailable."
                );
                let clear = flags.explicit_action_change
                    || flags.previous_action_selection != action_selection_fingerprint(&session);
                Ok(AssistantAddressReply {
                    text: UNAVAILABLE_REPLY.to_owned(),
                    address: None,
                    group: None,
                    choices: None,
                    clear_previous_actions: clear,
                })
            }
        };

        if let Some(ref path) = turn.context_path {
            if session.scope.is_some() {
                self.persist_stored_context(
                    &session,
                    path,
                    turn.request.user_id,
                    turn.structured_ttl,
                )
                .await;
            }
        }

        final_outcome
    }

    async fn execute_mcp_and_model_rounds(
        &self,
        session: &mut Conversation,
        mcp: &mut McpConnection,
        turn: &TurnContext<'_>,
        flags: &IntentFlags,
    ) -> Result<AssistantAddressReply, AssistantError> {
        let options = turn.options;
        let question = turn.request.question.as_str();
        let is_admin = turn.request.is_admin;
        let telegram_user_id = turn.request.user_id;
        let deadline = &turn.deadline;
        let now = turn.now;

        mcp.initialize(deadline).await?;
        let tools = mcp.list_tools(is_admin, deadline).await?;
        if !tools.contains_key("get_access") {
            return Err(AssistantError::Protocol);
        }
        let access = mcp.call("get_access", &json!({}), deadline).await?;
        verify_access(&access, telegram_user_id, is_admin)?;

        let max_calls = options.open_ai_assistant_max_tool_calls.clamp(1, 20) as usize;
        let group_budget =
            if tools.contains_key("list_sources") && tools.contains_key("get_schedule") {
                max_calls
            } else {
                0
            };
        // A bare number without a previously selected source cannot identify one region.
        // Don't let the model guess one (or offer a subscription) before clarification.
        if flags.new_group_choice
            && session
                .selected_source
                .as_ref()
                .and_then(|s| s.source_id.as_ref())
                .is_none()
        {
            let choices = verified_region_choices(mcp, session, deadline, group_budget).await?;
            return Ok(session.clarification_reply(turn, choices));
        }

        let mut resolved_contact_source: Option<String> = None;
        if !flags.technical_request
            && !flags.aggregate_request
            && (AssistantRequestedDay::is_location_clarification(question)
                || flags.explicit_contact_location)
            && tools.contains_key("resolve_location")
        {
            let mut loc = mcp
                .call(
                    "resolve_location",
                    &json!({ "query": truncate_chars(question, 200), "limit": 6 }),
                    deadline,
                )
                .await?;
            // The all-source street catalogue can exceed the MCP read limit.
            // Retry only a bare settlement, scoped to the supported oblasts. Kyiv city
            // is a configured source name resolved before scanning street catalogues.
            if !flags.contact_request
                && max_calls > 1
                && !question.to_lowercase().contains("обл")
                && loc
                    .pointer("/structuredContent/lookup_status")
                    .and_then(Value::as_str)
                    == Some("unavailable")
                && loc
                    .pointer("/structuredContent/reason")
                    .and_then(Value::as_str)
                    == Some("read_limit")
            {
                let scoped = format!("{question} Київська область Дніпропетровська область Одеська область Донецька область Миколаївська область");
                loc = mcp
                    .call(
                        "resolve_location",
                        &json!({ "query": scoped, "limit": 6 }),
                        deadline,
                    )
                    .await?;
            }
            // Keep the initial lookup: the model may never call resolve_location again.
            if !flags.contact_request && turn.request.chosen_address.is_none() {
                if let Some(choices) = build_location_choices(session, &loc, question) {
                    return Ok(session.clarification_reply(turn, choices));
                }
            }
            if remember_resolved_location(session, &loc) && flags.explicit_contact_location {
                resolved_contact_source = session
                    .selected_source
                    .as_ref()
                    .and_then(|s| s.source_id.clone());
            }
        }

        let mut presentation = AssistantDataPresentation::new();
        let mut address: Option<AssistantAddressCandidate> = None;
        let mut group: Option<AssistantGroupCandidate> = None;
        let mut groups: Vec<AssistantGroupCandidate> = Vec::new();
        let mut schedule_requests: Vec<Value> = Vec::new();
        let mut address_data_used = false;
        let mut mixed_statistics_read = false;
        let mut address_choice_required = false;
        let mut schedule_evidence: Vec<ScheduleEvidence> = Vec::new();
        let mut address_lookup_answer: Option<String> = None;
        let mut address_suggestions: Option<(String, AssistantAddressChoices)> = None;

        let mut chosen_preview: Option<(Value, Value)> = None;
        let requested_address = turn.request.chosen_address.clone().or_else(|| {
            flags
                .continuing_address
                .then(|| session.active_address.clone())
                .flatten()
        });
        let mut question_address = requested_address.clone();

        if let Some(ref req_addr) = requested_address {
            if tools.contains_key("address_preview") {
                let args = json!({
                    "source_id": req_addr.source_id,
                    "settlement": req_addr.settlement,
                    "street": req_addr.street,
                    "building": req_addr.building
                });
                let res = mcp.call("address_preview", &args, deadline).await?;
                address = remember_address_candidates(session, "address_preview", &args, &res);
                if let Some(ref confirmed) = address {
                    session.active_address = Some(confirmed.clone());
                } else if turn.request.chosen_address.is_some() {
                    session.active_address = None;
                }
                remember_verified_address_source(
                    session,
                    "address_preview",
                    &res,
                    address.as_ref(),
                );
                chosen_preview = Some((args, res));
                address_data_used = true;
                session.address_origin = true;
                session.selected_group = None;
            }
        }
        let chosen_confirmed = chosen_preview.is_some() && address.is_some();

        let mut owned_preview: Option<(Value, Value)> = None;
        let requested_owned_id = if !flags.aggregate_request
            && !flags.contact_request
            && !flags.new_group_choice
            && requested_address.is_none()
            && is_short_address_continuation(question)
        {
            session.owned_subscription_id
        } else {
            None
        };
        if let Some(owned_sub) = requested_owned_id {
            if tools.contains_key("address_state") {
                let args = json!({ "subscription_id": owned_sub });
                let res = mcp.call("address_state", &args, deadline).await?;
                remember_schedule_evidence(
                    &mut schedule_evidence,
                    "address_state",
                    &args,
                    &res,
                    None,
                );
                owned_preview = Some((args, res));
                address_data_used = true;
            }
        }

        let mut contact_result: Option<Value> = None;
        let mut contact_source = if flags.explicit_contact_location {
            resolved_contact_source
        } else {
            session
                .active_address
                .as_ref()
                .map(|a| a.source_id.clone())
                .or_else(|| {
                    session
                        .selected_source
                        .as_ref()
                        .and_then(|s| s.source_id.clone())
                })
        };
        if flags.contact_request {
            if let Some(ref csrc) = contact_source {
                if tools.contains_key("get_operator_contacts") {
                    contact_result = Some(
                        mcp.call(
                            "get_operator_contacts",
                            &json!({ "source_id": csrc }),
                            deadline,
                        )
                        .await?,
                    );
                }
            }
        }

        let mut system_content = build_system_prompt(is_admin, flags.technical_request, now);
        system_content.push_str(&build_selected_source_context(
            session.selected_source.as_ref(),
        ));
        system_content.push_str(&build_source_catalogue_context(&session.source_catalogue));
        system_content.push_str(&build_active_address_context(
            if flags.new_group_choice || flags.aggregate_request {
                None
            } else {
                session.active_address.as_ref()
            },
        ));
        system_content.push_str(&build_pending_selection_context(
            session,
            flags.contact_request,
        ));
        if flags.aggregate_request {
            if flags.public_building_stats {
                system_content.push_str(
                    "\nПоточний запит про кількість будинків або розподіл за чергами. Читай source_building_stats; графік окремої адреси не відповідає цьому запиту. \
Для джерела, названого користувачем зараз або явно обраного раніше, передай точний source_id із перевіреного каталогу (за потреби прочитай list_sources); пропущений source_id означає всі джерела й доречний лише коли джерело не задане або користувач явно просить усі джерела.\n",
                );
            } else if flags.own_address_count {
                system_content.push_str(
                    "\nПоточний запит про кількість власних адрес. Рахуй дозволені власні адреси через my_addresses; графік окремого будинку не є відповіддю про кількість.\n",
                );
            } else {
                system_content.push_str(
                    "\nПоточний запит про загальну кількість будинків. Така статистика доступна лише адміністратору; не підміняй загальний підсумок кількістю власних адрес користувача.\n",
                );
            }
        } else if let Some(day) = session.requested_day {
            system_content.push_str(&day.build_context());
        }
        if chosen_preview.is_none() {
            if !flags.new_group_choice && !flags.aggregate_request {
                system_content.push_str(&build_address_context(&session.address_candidates));
                system_content.push_str(build_address_origin_context(session.address_origin));
            }
        } else if turn.request.chosen_address.is_some() {
            system_content.push_str(build_chosen_address_context(chosen_confirmed));
        } else {
            system_content.push_str(build_continuing_address_context(chosen_confirmed));
        }
        system_content.push_str(&build_group_context(
            if flags.new_group_choice || flags.aggregate_request {
                None
            } else {
                session.selected_group.as_ref()
            },
        ));

        let mut messages: Vec<Value> = Vec::with_capacity(session.messages.len() + 8);
        messages.push(json!({ "role": "system", "content": system_content }));
        messages.extend(session.messages.iter().cloned());
        let max_input = options.open_ai_assistant_max_input_chars.clamp(80, 4000) as usize;
        messages.push(json!({ "role": "user", "content": truncate_chars(question, max_input) }));

        messages.push(json!({
            "role": "assistant",
            "content": Value::Null,
            "tool_calls": [{
                "id": "access_check",
                "type": "function",
                "function": { "name": "get_access", "arguments": "{}" }
            }]
        }));
        messages.push(json!({
            "role": "tool",
            "tool_call_id": "access_check",
            "content": limit_tool_result(&access, &mut presentation, now)
        }));

        if let Some((ref args, ref res)) = chosen_preview {
            let raw_args = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned());
            messages.push(json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{
                    "id": "address_choice",
                    "type": "function",
                    "function": { "name": "address_preview", "arguments": raw_args }
                }]
            }));
            remember_schedule_evidence(
                &mut schedule_evidence,
                "address_preview",
                args,
                res,
                address.as_ref(),
            );
            messages.push(json!({
                "role": "tool",
                "tool_call_id": "address_choice",
                "content": limit_requested_tool_result(res, &mut presentation, session.requested_day, now)
            }));
        }

        if let Some((ref args, ref res)) = owned_preview {
            let raw_args = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned());
            messages.push(json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{
                    "id": "owned_address_check",
                    "type": "function",
                    "function": { "name": "address_state", "arguments": raw_args }
                }]
            }));
            messages.push(json!({
                "role": "tool",
                "tool_call_id": "owned_address_check",
                "content": limit_requested_tool_result(res, &mut presentation, session.requested_day, now)
            }));
        }

        let max_rounds = options.open_ai_assistant_max_tool_rounds.clamp(1, 8) as usize;
        let mut total_calls: usize = 0;
        let tool_defs: Vec<Value> = tools.values().cloned().collect();

        for round in 0..=max_rounds {
            let final_round = round == max_rounds || total_calls >= max_calls;
            let completion = self
                .complete_chat(
                    &turn.open_ai_uri,
                    options,
                    &messages,
                    &tool_defs,
                    final_round,
                    deadline,
                )
                .await?;
            let calls: Vec<Value> = completion
                .get("tool_calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if calls.is_empty() {
                let mut answer = completion
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or(AssistantError::Protocol)?
                    .to_owned();

                if flags.contact_request {
                    if let (Some(ref contacts), Some(ref csrc)) = (&contact_result, &contact_source)
                    {
                        if let Some(contact_data) = try_tool_data(contacts) {
                            if let Some(contact_answer) =
                                AssistantOperatorContacts::try_build_reply(&contact_data, csrc)
                            {
                                answer = contact_answer;
                            } else {
                                answer = "Зараз не вдалося перевірити контакти оператора для цієї адреси. Спробуйте ще раз пізніше.".to_owned();
                            }
                        } else {
                            answer = "Зараз не вдалося перевірити контакти оператора для цієї адреси. Спробуйте ще раз пізніше.".to_owned();
                        }
                    } else if contact_source.is_some() {
                        answer = "Зараз не вдалося перевірити контакти оператора для цієї адреси. Спробуйте ще раз пізніше.".to_owned();
                    } else {
                        answer = "Уточніть населений пункт і область, щоб я перевірив контакти потрібного оператора.".to_owned();
                    }
                }

                if flags.new_group_choice {
                    if !group
                        .as_ref()
                        .is_some_and(|g| evidence_helpers::is_explicit_group_request(question, g))
                    {
                        let remaining = group_budget.saturating_sub(total_calls);
                        let choices =
                            verified_region_choices(mcp, session, deadline, remaining).await?;
                        return Ok(session.clarification_reply(turn, choices));
                    }
                    address_suggestions = None;
                }

                if !flags.aggregate_request
                    && !mixed_statistics_read
                    && !flags.technical_request
                    && address_suggestions.is_none()
                    && session.schedule_intent
                    && !AssistantRequestedDay::is_comparison_or_period_request(question)
                {
                    if let Some(requested_day) = session.requested_day {
                        if address_choice_required && address.is_none() && !flags.new_group_choice {
                            answer = "Уточніть номер будинку або оберіть потрібну адресу, щоб я перевірив її графік.".to_owned();
                        } else if let Some(verified) = try_verified_schedule_reply(
                            &schedule_evidence,
                            address.as_ref().or(requested_address.as_ref()),
                            group.as_ref(),
                            !session.address_origin || flags.new_group_choice,
                            flags.new_group_choice,
                            requested_day,
                            now,
                        ) {
                            answer = verified;
                        } else if session.owned_subscription_id.is_some() && !flags.new_group_choice
                        {
                            answer = format!(
                                "Зараз не вдалося підтвердити погодинний графік вашої адреси на {}. Спробуйте перевірити ще раз пізніше.",
                                requested_day.date.format("%d.%m.%Y")
                            );
                        }
                    }
                }

                if session.power_status_intent
                    && !flags.contact_request
                    && !flags.technical_request
                    && !flags.aggregate_request
                    && address_suggestions.is_none()
                    && session.requested_day.map(|d| d.date) == Some(flags.today_date)
                {
                    if let Some(power_answer) = try_verified_power_status_reply(
                        &schedule_evidence,
                        address.as_ref().or(requested_address.as_ref()),
                        group.as_ref(),
                        !session.address_origin || flags.new_group_choice,
                        flags.new_group_choice,
                        now,
                    ) {
                        answer = power_answer;
                    } else if !schedule_evidence.is_empty()
                        || requested_address.is_some()
                        || session.owned_subscription_id.is_some()
                    {
                        answer = "Зараз не вдалося підтвердити стан відключення для цієї адреси або черги. Фактична наявність світла невідома. Спробуйте перевірити ще раз пізніше.".to_owned();
                    } else {
                        answer = "Напишіть населений пункт, вулицю й номер будинку або область і номер черги. Без перевірки цих даних не можу підтвердити стан відключення чи наявність світла.".to_owned();
                    }
                }

                if !flags.contact_request && address.is_none() && address_suggestions.is_none() {
                    if let Some(ref lookup_ans) = address_lookup_answer {
                        answer = lookup_ans.clone();
                    }
                }

                let raw_final = address_suggestions
                    .as_ref()
                    .map(|(t, _)| t.as_str())
                    .unwrap_or(answer.as_str());
                let formatted = presentation.format_answer(raw_final, flags.technical_request);
                let final_answer = truncate_chars(&formatted, 3400).to_owned();

                if flags.new_group_choice {
                    address = None;
                    session.active_address = None;
                    session.address_candidates.clear();
                    session.address_origin = false;
                    session.selected_group = group.clone();
                    if group.is_some() {
                        session.pending_group = None;
                    }
                }

                if let Some(ref g) = group {
                    if session.address_origin
                        && !address_data_used
                        && evidence_helpers::is_explicit_group_request(question, g)
                    {
                        session.address_origin = false;
                        session.address_candidates.clear();
                        session.active_address = None;
                        session.selected_group = Some(g.clone());
                    }
                }
                if session.address_origin {
                    group = None;
                }
                if group.is_some() {
                    session.pending_group = None;
                }

                session.record_exchange(question, &final_answer, options);

                tracing::info!(
                    role = if is_admin { "admin" } else { "user" },
                    rounds = round + 1,
                    tool_calls = total_calls,
                    response_chars = final_answer.chars().count(),
                    "Power assistant completed."
                );

                let clear_previous_actions = flags.explicit_action_change
                    || flags.previous_action_selection != action_selection_fingerprint(session);

                return Ok(AssistantAddressReply {
                    text: final_answer,
                    address,
                    group,
                    choices: address_suggestions.map(|(_, c)| c),
                    clear_previous_actions,
                });
            }

            if final_round || calls.len() > max_calls.saturating_sub(total_calls) {
                return Err(AssistantError::Protocol);
            }

            messages.push(completion);

            let mut pending_calls = calls.len();
            for call in calls {
                pending_calls = pending_calls.saturating_sub(1);
                total_calls += 1;

                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or(AssistantError::Protocol)?;
                let func = call
                    .get("function")
                    .and_then(Value::as_object)
                    .ok_or(AssistantError::Protocol)?;
                let name = func
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or(AssistantError::Protocol)?;
                if !tools.contains_key(name) {
                    return Err(AssistantError::Protocol);
                }
                let raw_args = func
                    .get("arguments")
                    .and_then(Value::as_str)
                    .ok_or(AssistantError::Protocol)?;
                if raw_args.chars().count() > 16_000 {
                    return Err(AssistantError::Protocol);
                }
                let parsed_args: Value =
                    serde_json::from_str(raw_args).map_err(|_| AssistantError::Protocol)?;
                if !parsed_args.is_object() {
                    return Err(AssistantError::Protocol);
                }

                let mut arguments = normalize_tool_arguments(name, &parsed_args);
                arguments = apply_selected_source(
                    name,
                    &arguments,
                    session.selected_source.as_ref(),
                    question,
                );

                if let Some(req_owned) = requested_owned_id {
                    if matches!(
                        name,
                        "address_state"
                            | "my_addresses"
                            | "address_history"
                            | "search_addresses"
                            | "address_preview"
                    ) {
                        let requested_same = name == "address_state"
                            && arguments.get("subscription_id").and_then(Value::as_i64)
                                == Some(req_owned);
                        let repeated = if requested_same {
                            owned_preview
                                .as_ref()
                                .map(|(_, r)| r.clone())
                                .unwrap_or_else(|| json!({ "isError": true }))
                        } else {
                            json!({
                                "isError": true,
                                "active_address_required": true,
                                "notice": "Уточнення стосується раніше обраної власної адреси. Її повторно прочитано через address_state вище; не підміняйте іншою адресою."
                            })
                        };
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": limit_requested_tool_result(&repeated, &mut presentation, session.requested_day, now)
                        }));
                        continue;
                    }
                }

                if flags.aggregate_request
                    && matches!(
                        name,
                        "get_schedule"
                            | "search_addresses"
                            | "address_preview"
                            | "my_addresses"
                            | "address_state"
                            | "address_history"
                    )
                {
                    let aggregate_only = if !flags.own_address_count {
                        json!({
                            "isError": true,
                            "aggregate_required": true,
                            "notice": if flags.public_building_stats {
                                "Запит стосується підрахунку будинків. Використайте source_building_stats; графіки й окремі адреси не дають точного загального підсумку."
                            } else {
                                "Загальна статистика будинків доступна лише адміністратору. Не підміняйте її кількістю особистих адрес користувача."
                            }
                        })
                    } else {
                        mcp.call(name, &arguments, deadline).await?
                    };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": limit_tool_result(&aggregate_only, &mut presentation, now)
                    }));
                    continue;
                }

                if name == "get_schedule" {
                    schedule_requests.push(arguments.clone());
                    session.selected_group = None;
                }
                if matches!(
                    name,
                    "search_addresses"
                        | "address_preview"
                        | "my_addresses"
                        | "address_state"
                        | "address_history"
                ) {
                    address_data_used = true;
                    session.address_origin = true;
                    session.selected_group = None;
                }
                if matches!(name, "search_addresses" | "address_preview") {
                    session.owned_subscription_id = None;
                }

                let awaiting_address_choice = address_choice_required
                    && matches!(name, "search_addresses" | "address_preview");
                let choice_already_confirmed = requested_address.is_some()
                    && matches!(name, "search_addresses" | "address_preview");
                let different_address_would_replace = question_address.is_some()
                    && (name == "search_addresses"
                        || (name == "address_preview"
                            && read_address_candidate(&arguments) != question_address));
                let saved_address_would_replace = question_address.is_some()
                    && matches!(name, "my_addresses" | "address_state" | "address_history");

                if !awaiting_address_choice
                    && !choice_already_confirmed
                    && !different_address_would_replace
                    && (name == "search_addresses"
                        || (name == "address_preview"
                            && read_address_candidate(&arguments) != session.active_address)
                        || (!flags.continuing_address
                            && matches!(name, "address_state" | "address_history")))
                {
                    session.active_address = None;
                    session.address_candidates.clear();
                }

                let mut result = if saved_address_would_replace {
                    json!({
                        "isError": true,
                        "active_address_required": true,
                        "notice": "Уточнення стосується явно обраної адреси, перевіреної через address_preview вище. Не підміняйте її збереженою адресою; відповідайте за перевіркою обраної адреси."
                    })
                } else if awaiting_address_choice {
                    json!({
                        "isError": true,
                        "selection_required": true,
                        "notice": "Пошук повернув неоднозначну адресу або припущення. Спочатку попросіть користувача вибрати варіант; не обирайте його в цій відповіді."
                    })
                } else if choice_already_confirmed || different_address_would_replace {
                    let confirmed_or_question = chosen_confirmed || question_address.is_some();
                    json!({
                        "isError": true,
                        "already_confirmed": confirmed_or_question,
                        "notice": if confirmed_or_question {
                            "Обрану адресу вже перевірено через address_preview вище. Відповідайте за цими даними; іншу адресу в цій відповіді не перевіряйте."
                        } else {
                            "Було обрано конкретну адресу, але її перевірка вище не вдалася. Скажіть про недоступність даних цієї адреси; не підміняйте її іншою адресою."
                        }
                    })
                } else {
                    mcp.call(name, &arguments, deadline).await?
                };

                if total_calls + pending_calls < max_calls
                    && should_retry_scoped_building_statistics(name, &arguments, &result)
                {
                    tokio::select! {
                        biased;
                        () = deadline.cancelled() => return Err(AssistantError::Cancelled),
                        () = tokio::time::sleep(Duration::from_millis(250)) => {}
                    }
                    total_calls += 1;
                    result = mcp.call(name, &arguments, deadline).await?;
                }

                // Transient read failures (`lookup_status=unavailable`, capacity reached) are
                // retried inside the bot so the user is not asked to retry manually.
                for delay_ms in [400_u64, 900] {
                    if total_calls + pending_calls >= max_calls
                        || !should_retry_transient_read(name, &result)
                    {
                        break;
                    }
                    tokio::select! {
                        biased;
                        () = deadline.cancelled() => return Err(AssistantError::Cancelled),
                        () = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                    total_calls += 1;
                    result = mcp.call(name, &arguments, deadline).await?;
                }

                if flags.mixed_statistics_request
                    && matches!(name, "source_building_stats" | "service_overview")
                {
                    mixed_statistics_read = true;
                }

                if name == "search_addresses"
                    && !awaiting_address_choice
                    && !choice_already_confirmed
                {
                    if let Some(ref warmer) = turn.request.warm_street {
                        result = warm_catalog_street_if_needed(
                            mcp,
                            &arguments,
                            result,
                            warmer.as_ref(),
                            deadline,
                        )
                        .await?;
                    }
                }

                if matches!(name, "search_addresses" | "address_preview")
                    && !awaiting_address_choice
                    && !choice_already_confirmed
                    && !different_address_would_replace
                {
                    address_lookup_answer = try_build_address_lookup_reply(&result);
                }

                if name == "search_addresses"
                    && !awaiting_address_choice
                    && !choice_already_confirmed
                    && !different_address_would_replace
                {
                    if let Some(q) = arguments.get("query").and_then(Value::as_str) {
                        let q_len = q.chars().count();
                        if (1..=1000).contains(&q_len) {
                            session.pending_address_query = Some(q.to_owned());
                        }
                    }
                }

                if name == "get_schedule" {
                    let selected_group = read_group_candidate(&arguments, &result);
                    if let Some(ref sg) = selected_group {
                        if !groups.contains(sg) {
                            groups.push(sg.clone());
                        }
                    }
                    group = match selected_group {
                        Some(sg)
                            if groups.len() == 1
                                && requests_select_only_group(&schedule_requests, &sg, &result) =>
                        {
                            Some(sg)
                        }
                        _ => None,
                    };
                    session.selected_group = if session.address_origin {
                        None
                    } else {
                        group.clone()
                    };
                }

                if matches!(name, "search_addresses" | "address_preview")
                    && !choice_already_confirmed
                    && !different_address_would_replace
                {
                    if !awaiting_address_choice {
                        address = remember_address_candidates(session, name, &arguments, &result);
                        session.active_address = address.clone();
                        if address.is_some() {
                            session.pending_address_query = None;
                        }
                        if flags.contact_request && flags.explicit_contact_location {
                            if let Some(ref addr) = address {
                                contact_source = Some(addr.source_id.clone());
                            }
                        }
                        remember_verified_address_source(session, name, &result, address.as_ref());
                        if name == "search_addresses" {
                            address_suggestions = build_address_suggestions(session, &result);
                        }
                    }
                    if name == "search_addresses" {
                        address_choice_required |=
                            address.is_none() && !session.address_candidates.is_empty();
                    }
                }

                if question_address.is_none()
                    && !flags.new_group_choice
                    && address.is_some()
                    && !AssistantRequestedDay::is_comparison_or_period_request(question)
                    && is_address_continuation(question, address.as_ref())
                {
                    question_address = address.clone();
                }

                if !flags.aggregate_request
                    && !flags.technical_request
                    && flags.previous_schedule_intent
                    && address.is_some()
                    && is_address_continuation(question, address.as_ref())
                {
                    session.schedule_intent = true;
                    session.requested_day =
                        AssistantRequestedDay::resolve(question, flags.previous_day, now, true);
                }

                if !flags.aggregate_request
                    && !flags.technical_request
                    && !flags.contact_request
                    && flags.previous_power_intent
                    && address.is_some()
                    && is_address_continuation(question, address.as_ref())
                {
                    session.power_status_intent = true;
                    session.requested_day = if AssistantRequestedDay::has_explicit_day(question) {
                        AssistantRequestedDay::resolve(question, flags.previous_day, now, true)
                    } else {
                        Some(AssistantRequestedDay::new(flags.today_date))
                    };
                    if session.requested_day.map(|d| d.date) != Some(flags.today_date) {
                        session.power_status_intent = false;
                        session.schedule_intent = true;
                    }
                }

                if name == "address_state" {
                    if let Some(owned_data) = try_tool_data(&result) {
                        if let (Some(sub_id), Some(actual_sub_id)) = (
                            arguments.get("subscription_id").and_then(Value::as_i64),
                            owned_data.get("subscription_id").and_then(Value::as_i64),
                        ) {
                            if sub_id > 0 && actual_sub_id == sub_id {
                                session.owned_subscription_id = Some(sub_id);
                            }
                        }
                    }
                }

                if name == "get_operator_contacts" {
                    if let (Some(ref csrc), Some(arg_src)) = (
                        &contact_source,
                        arguments.get("source_id").and_then(Value::as_str),
                    ) {
                        if arg_src == csrc {
                            contact_result = Some(result.clone());
                        }
                    }
                }

                remember_source_catalogue(session, name, &result);
                if name == "resolve_location"
                    && !awaiting_address_choice
                    && !choice_already_confirmed
                {
                    if let Some(location_choices) =
                        build_location_choices(session, &result, question)
                    {
                        address_suggestions = Some(location_choices);
                    }
                }
                if name == "resolve_location"
                    && remember_resolved_location(session, &result)
                    && flags.contact_request
                    && flags.explicit_contact_location
                {
                    contact_source = session
                        .selected_source
                        .as_ref()
                        .and_then(|s| s.source_id.clone());
                }

                if name != "source_building_stats"
                    || flags.public_building_stats
                    || mixed_statistics_read
                    || (!flags.aggregate_request && !session.schedule_intent)
                {
                    remember_selected_source(session, name, &arguments, &result);
                }

                if let Some(ref remembered_group) = session.selected_group {
                    if Some(remembered_group.source_id.as_str())
                        != session
                            .selected_source
                            .as_ref()
                            .and_then(|s| s.source_id.as_deref())
                    {
                        session.selected_group = None;
                    }
                }
                if let Some(ref g) = group {
                    if Some(g.source_id.as_str())
                        != session
                            .selected_source
                            .as_ref()
                            .and_then(|s| s.source_id.as_deref())
                    {
                        group = None;
                    }
                }

                if !choice_already_confirmed
                    && !different_address_would_replace
                    && !saved_address_would_replace
                    && !awaiting_address_choice
                {
                    remember_schedule_evidence(
                        &mut schedule_evidence,
                        name,
                        &arguments,
                        &result,
                        address.as_ref(),
                    );
                }

                let tool_content =
                    if matches!(name, "get_schedule" | "address_preview" | "address_state") {
                        limit_requested_tool_result(
                            &result,
                            &mut presentation,
                            session.requested_day,
                            now,
                        )
                    } else {
                        limit_tool_result(&result, &mut presentation, now)
                    };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": tool_content
                }));
            }
        }

        Err(AssistantError::Protocol)
    }

    async fn complete_chat(
        &self,
        uri: &Url,
        options: &OpenAiAssistantOptions,
        messages: &[Value],
        tools: &[Value],
        final_round: bool,
        cancel: &CancellationToken,
    ) -> Result<Value, AssistantError> {
        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }
        let model = options.open_ai_model.trim();
        let max_completion_tokens = options
            .open_ai_assistant_max_tokens
            .clamp(80, 32_000)
            .saturating_mul(3)
            .clamp(1200, 16_000);

        let mut payload = Map::new();
        payload.insert("model".to_owned(), Value::String(model.to_owned()));
        payload.insert(
            "max_completion_tokens".to_owned(),
            Value::Number(max_completion_tokens.into()),
        );
        payload.insert("messages".to_owned(), Value::Array(messages.to_vec()));
        payload.insert("tools".to_owned(), Value::Array(tools.to_vec()));
        payload.insert(
            "tool_choice".to_owned(),
            Value::String(if final_round { "none" } else { "auto" }.to_owned()),
        );
        payload.insert("parallel_tool_calls".to_owned(), Value::Bool(false));
        payload.insert("store".to_owned(), Value::Bool(true));

        if let Some(effort) = select_tool_reasoning_effort(model) {
            payload.insert(
                "reasoning_effort".to_owned(),
                Value::String(effort.to_owned()),
            );
        } else {
            let temp = options.open_ai_assistant_temperature.clamp(0.0, 1.0);
            if let Some(n) = serde_json::Number::from_f64(temp) {
                payload.insert("temperature".to_owned(), Value::Number(n));
            }
        }

        let body_bytes =
            serde_json::to_vec(&Value::Object(payload)).map_err(|_| AssistantError::Protocol)?;
        let req = self
            .inner
            .openai_http
            .post(uri.clone())
            .header(
                AUTHORIZATION,
                format!("Bearer {}", options.open_ai_api_key.trim()),
            )
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes);

        let fut = async {
            let response = req.send().await.map_err(|_| AssistantError::Protocol)?;
            if !response.status().is_success() {
                return Err(AssistantError::Protocol);
            }
            let bytes = read_bounded_bytes(response, MAX_RESPONSE_BYTES)
                .await
                .map_err(|_| AssistantError::Protocol)?;
            let doc: Value =
                serde_json::from_slice(&bytes).map_err(|_| AssistantError::Protocol)?;
            let message = doc
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("message"))
                .filter(|m| m.is_object())
                .cloned()
                .ok_or(AssistantError::Protocol)?;
            Ok(message)
        };

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AssistantError::Cancelled),
            res = fut => res,
        }
    }

    async fn restore_stored_context(
        &self,
        session: &mut Conversation,
        path: &Path,
        user_id: i64,
        scope: &str,
        now: DateTime<Utc>,
        cancel: &CancellationToken,
    ) -> Result<(), AssistantError> {
        let loaded = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AssistantError::Cancelled),
            res = self.inner.context_store.load(path, user_id, scope, now) => res,
        };
        match loaded {
            Ok(Some(stored)) => {
                session.active_address = stored.address;
                session.owned_subscription_id = stored.owned_subscription_id;
                session.selected_group = stored.group;
                session.selected_source = stored.source_id.clone().map(|sid| SelectedSource {
                    source_id: Some(sid),
                    label: stored.source_label.clone(),
                });
                if let (Some(sid), Some(lbl)) = (stored.source_id, stored.source_label) {
                    session.source_catalogue.insert(sid, lbl);
                }
                session.address_origin =
                    session.active_address.is_some() || session.owned_subscription_id.is_some();
                session.requested_day = stored.requested_date.map(AssistantRequestedDay::new);
                session.schedule_intent = stored.schedule_intent;
                session.power_status_intent = stored.power_status_intent;
                session.pending_group = stored.pending_group;
                session.pending_address_query = stored.pending_address_query;
                session.last_used = stored.updated_at;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    failure = ?std::mem::discriminant(&err),
                    "Assistant structured context could not be restored."
                );
            }
        }
        Ok(())
    }

    async fn persist_stored_context(
        &self,
        session: &Conversation,
        path: &Path,
        user_id: i64,
        retention: Duration,
    ) {
        let Some(ref scope) = session.scope else {
            return;
        };
        let stored = AssistantStoredContext {
            scope: scope.clone(),
            updated_at: self.inner.clock.utc_now(),
            address: session.active_address.clone(),
            owned_subscription_id: session.owned_subscription_id,
            group: session.selected_group.clone(),
            source_id: session
                .selected_source
                .as_ref()
                .and_then(|s| s.source_id.clone()),
            source_label: session
                .selected_source
                .as_ref()
                .and_then(|s| s.label.clone()),
            requested_date: session.requested_day.map(|d| d.date),
            schedule_intent: session.schedule_intent,
            power_status_intent: session.power_status_intent,
            pending_group: session.pending_group.clone(),
            pending_address_query: session.pending_address_query.clone(),
        };
        if let Err(err) = self
            .inner
            .context_store
            .save(path, user_id, &stored, retention)
            .await
        {
            tracing::warn!(
                failure = ?std::mem::discriminant(&err),
                "Assistant structured context could not be saved."
            );
        }
    }

    async fn delete_stored_context(
        &self,
        path: &Path,
        user_id: i64,
        cancel: &CancellationToken,
    ) -> Result<(), AssistantError> {
        let res = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AssistantError::Cancelled),
            r = self.inner.context_store.delete(path, user_id) => r,
        };
        if let Err(err) = res {
            tracing::warn!(
                failure = ?std::mem::discriminant(&err),
                "Assistant structured context could not be cleared."
            );
            return Err(AssistantError::ContextResetFailed);
        }
        Ok(())
    }

    fn validate_endpoint(&self, raw: &str) -> Option<Url> {
        #[cfg(test)]
        {
            crate::http_util::validate_endpoint_with_test_flag(
                raw,
                self.inner.allow_test_http_loopback,
            )
        }
        #[cfg(not(test))]
        {
            crate::http_util::validate_https_endpoint(raw)
        }
    }

    #[cfg(test)]
    pub(crate) async fn stored_catalogue_for_test(&self, user_id: i64) -> HashMap<String, String> {
        let entry = self.inner.sessions.lock().get(&user_id).cloned();
        match entry {
            Some(e) => e.gate.lock().await.source_catalogue.clone(),
            None => HashMap::new(),
        }
    }
}

fn prepare_session_intents(session: &mut Conversation, turn: &TurnContext<'_>) -> IntentFlags {
    let question = turn.request.question.as_str();
    let is_admin = turn.request.is_admin;
    let chosen_address = &turn.request.chosen_address;

    let previous_action_selection = action_selection_fingerprint(session);
    let previous_day = session.requested_day;
    let previous_schedule_intent = session.schedule_intent;
    let previous_power_intent = session.power_status_intent;

    let technical_request = AssistantDataPresentation::is_technical_request(question);
    let contact_request = AssistantOperatorContacts::is_contact_request(question);
    let explicit_contact_location = contact_request && contact_has_explicit_location(question);
    let explicit_action_change = explicit_contact_location
        || chosen_address.is_some()
        || is_new_group_choice(question)
        || AssistantRequestedDay::is_location_clarification(question);

    let aggregate_followup = session.aggregate_intent && is_source_continuation(question);
    let own_address_count = (is_own_address_statistics_request(question)
        && is_building_statistics_request(question, true))
        || (aggregate_followup && session.own_address_aggregate_intent);
    let aggregate_request = !technical_request
        && chosen_address.is_none()
        && (is_building_statistics_request(question, false)
            || own_address_count
            || aggregate_followup);
    let public_building_stats = aggregate_request && is_admin && !own_address_count;
    let mixed_statistics_request = !aggregate_request && is_mixed_statistics_request(question);

    session.aggregate_intent = aggregate_request;
    session.own_address_aggregate_intent = aggregate_request && own_address_count;

    let continuing_address = !aggregate_request
        && chosen_address.is_none()
        && session.active_address.is_some()
        && is_address_continuation(question, session.active_address.as_ref());
    let slot_clarification =
        AssistantRequestedDay::is_clarification(question) || is_new_group_choice(question);
    let continuing_power = previous_power_intent
        && (chosen_address.is_some() || continuing_address || slot_clarification);
    let power_question = AssistantReplyEvidence::is_power_status_request(question);
    session.power_status_intent = !aggregate_request
        && !technical_request
        && !contact_request
        && (power_question || continuing_power);

    let continuing_schedule = session.schedule_intent
        && (chosen_address.is_some() || continuing_address || slot_clarification);
    session.requested_day = if aggregate_request {
        previous_day
    } else {
        AssistantRequestedDay::resolve(
            question,
            previous_day,
            turn.now,
            continuing_address || chosen_address.is_some(),
        )
    };
    session.schedule_intent = if aggregate_request {
        previous_schedule_intent
    } else {
        !technical_request
            && !contact_request
            && (AssistantRequestedDay::looks_like_schedule_request(question) || continuing_schedule)
    };

    let today_date = turn.now.with_timezone(&Kyiv).date_naive();
    if session.power_status_intent {
        if AssistantRequestedDay::has_explicit_day(question)
            && session.requested_day.map(|d| d.date) != Some(today_date)
        {
            session.power_status_intent = false;
            session.schedule_intent = true;
        } else if !AssistantRequestedDay::has_explicit_day(question) {
            session.requested_day = Some(AssistantRequestedDay::new(today_date));
        }
    }

    let new_group_choice = !aggregate_request && is_new_group_choice(question);
    if new_group_choice {
        session.pending_group = AssistantRequestedDay::read_group_choice(question);
        session.address_origin = false;
        session.pending_address_query = None;
        session.owned_subscription_id = None;
        if session.requested_day.is_none() {
            session.requested_day = previous_day;
        }
        session.active_address = None;
        session.address_candidates.clear();
        session.selected_group = None;
    }
    if let Some(ref chosen) = chosen_address {
        if session.active_address.as_ref() != Some(chosen) {
            session.active_address = None;
            session.address_candidates.clear();
        }
        session.selected_group = None;
        session.address_origin = true;
        session.owned_subscription_id = None;
    }

    IntentFlags {
        today_date,
        technical_request,
        contact_request,
        explicit_contact_location,
        explicit_action_change,
        previous_action_selection,
        previous_day,
        previous_schedule_intent,
        previous_power_intent,
        aggregate_request,
        own_address_count,
        public_building_stats,
        mixed_statistics_request,
        continuing_address,
        new_group_choice,
    }
}

struct AbortHandleGuard(tokio::task::JoinHandle<()>);

impl Drop for AbortHandleGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ActiveRequestGuard {
    entry: Arc<SessionEntry>,
    clock: Arc<dyn AssistantClock>,
    update_last_used: bool,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        let mut meta = self.entry.meta.lock();
        if self.update_last_used {
            meta.last_used = self.clock.utc_now();
        }
        meta.active_requests = meta.active_requests.saturating_sub(1);
    }
}

/// Computes the UPPERCASE SHA-256 hex scope hash matching `PowerMcpAssistantClient.cs:133`.
pub fn compute_scope_hash(
    is_admin: bool,
    mcp_uri: &Url,
    mcp_token: &str,
    model: &str,
    open_ai_uri: &Url,
    open_ai_api_key: &str,
) -> String {
    let role_bool = if is_admin { "True" } else { "False" };
    let input =
        format!("{role_bool}|{mcp_uri}|{mcp_token}|{model}|{open_ai_uri}|{open_ai_api_key}");
    hex::encode_upper(Sha256::digest(input.as_bytes()))
}

fn action_selection_fingerprint(session: &Conversation) -> String {
    serde_json::to_string(&json!({
        "address": session.active_address,
        "owned_id": session.owned_subscription_id,
        "group": session.selected_group,
        "source": session.selected_source.as_ref().and_then(|s| s.source_id.as_deref()),
        "pending_group": session.pending_group,
        "pending_address": session.pending_address_query
    }))
    .unwrap_or_default()
}

fn verify_access(
    result: &Value,
    telegram_user_id: i64,
    is_admin: bool,
) -> Result<(), AssistantError> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(AssistantError::McpAccessDenied);
    }
    let access: Value = if let Some(sc) = result.get("structuredContent") {
        sc.clone()
    } else {
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .ok_or(AssistantError::McpAccessDenied)?;
        serde_json::from_str(text).map_err(|_| AssistantError::McpAccessDenied)?
    };

    let obj = access.as_object().ok_or(AssistantError::McpAccessDenied)?;
    let verified_id = obj
        .get("telegram_id")
        .and_then(Value::as_i64)
        .ok_or(AssistantError::McpAccessDenied)?;
    let read_only = obj
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .ok_or(AssistantError::McpAccessDenied)?;

    if verified_id != telegram_user_id
        || !read_only
        || role != if is_admin { "admin" } else { "user" }
    {
        return Err(AssistantError::McpAccessDenied);
    }
    Ok(())
}

fn should_retry_scoped_building_statistics(tool: &str, arguments: &Value, result: &Value) -> bool {
    if !is_scoped_building_statistics(tool, arguments) {
        return false;
    }
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(content) = result.get("content").and_then(Value::as_array) else {
        return false;
    };
    if content.len() != 1 {
        return false;
    }
    let Some(item) = content.first().and_then(Value::as_object) else {
        return false;
    };
    if item.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    matches!(
        item.get("text").and_then(Value::as_str),
        Some(
            "MCP query capacity reached; retry shortly"
                | "Exact cached-house statistics exceeded the read-only scan limit. Retry for one source; no partial count was returned."
                | "The exact read-only cached-house scan could not finish. Retry for one source; no partial count was returned."
        )
    )
}

/// Detects a transient failure of a read-only address/schedule tool that is safe to retry.
fn should_retry_transient_read(tool: &str, result: &Value) -> bool {
    if !matches!(
        tool,
        "search_addresses" | "address_preview" | "address_state" | "get_schedule" | "my_addresses"
    ) {
        return false;
    }
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if result
        .get("structuredContent")
        .and_then(|sc| sc.get("lookup_status"))
        .and_then(Value::as_str)
        == Some("unavailable")
    {
        return true;
    }
    result
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.len() == 1
                && items[0].get("text").and_then(Value::as_str)
                    == Some("MCP query capacity reached; retry shortly")
        })
}

/// Only enabled sources with a real day-by-group schedule qualify for a button.
/// Keep partial results if a provider fails, never fall back to unverified regions.
async fn verified_region_choices(
    mcp: &mut McpConnection,
    session: &mut Conversation,
    deadline: &CancellationToken,
    budget: usize,
) -> Result<(String, AssistantAddressChoices), AssistantError> {
    let requested = session
        .pending_group
        .as_deref()
        .ok_or(AssistantError::Protocol)?;
    let upper = requested.to_ascii_uppercase();
    let group = upper.strip_prefix("GPV").unwrap_or(&upper);
    session.selected_source = None;
    session.selected_group = None;
    let mut regions = Vec::new();
    if budget > 1 && group.len() <= 40 {
        let check = async {
            let listed = mcp.call("list_sources", &json!({}), deadline).await?;
            let Some(data) = try_tool_data(&listed) else {
                return Ok(());
            };
            let Some(sources) = data.get("sources").and_then(Value::as_array) else {
                return Ok(());
            };
            let enabled = REGION_CHOICES.into_iter().filter(|(id, _)| {
                sources.iter().any(|src| {
                    src.get("id").and_then(Value::as_str) == Some(*id)
                        && src.get("enabled").and_then(Value::as_bool) == Some(true)
                        && src.get("has_data").and_then(Value::as_bool) != Some(false)
                })
            });
            for (id, label) in enabled.take(budget - 1) {
                // Without group, get_schedule omits non-standard keys such as 9.1
                // from days[].groups in regions with many queues.
                let args = json!({ "source_id": id, "group": group });
                match mcp.call("get_schedule", &args, deadline).await {
                    Ok(result) if has_published_group(&args, &result) => regions.push(label),
                    Err(e @ (AssistantError::Cancelled | AssistantError::McpAccessDenied)) => {
                        return Err(e);
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        if let Ok(Err(e @ (AssistantError::Cancelled | AssistantError::McpAccessDenied))) =
            tokio::time::timeout(Duration::from_secs(8), check).await
        {
            return Err(e);
        }
    }
    Ok(region_choices_for(group, &regions))
}

async fn warm_catalog_street_if_needed(
    mcp: &mut McpConnection,
    arguments: &Value,
    result: Value,
    warmer: &dyn StreetWarmer,
    cancel: &CancellationToken,
) -> Result<Value, AssistantError> {
    let Some(data) = try_tool_data(&result) else {
        return Ok(result);
    };
    let matches_empty = data
        .get("matches")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let Some(streets) = data.get("catalog_streets").and_then(Value::as_array) else {
        return Ok(result);
    };
    if !matches_empty || streets.is_empty() {
        return Ok(result);
    }

    let mut uncached_exact: Vec<(String, String, String)> = Vec::new();
    for item in streets {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kind = obj.get("match_kind").and_then(Value::as_str);
        let cached = obj.get("houses_cached").and_then(Value::as_bool) == Some(true);
        let source_id = obj.get("source_id").and_then(Value::as_str).unwrap_or("");
        let settlement = obj.get("settlement").and_then(Value::as_str).unwrap_or("");
        let street = obj.get("street").and_then(Value::as_str).unwrap_or("");
        if kind == Some("exact_street")
            && !cached
            && !source_id.trim().is_empty()
            && (!street.trim().is_empty() || !settlement.trim().is_empty())
        {
            uncached_exact.push((
                source_id.to_owned(),
                settlement.to_owned(),
                street.to_owned(),
            ));
        }
    }
    if uncached_exact.is_empty() {
        return Ok(result);
    }

    let mut any_warmed = false;
    for (source_id, settlement, street) in uncached_exact.iter().take(2) {
        match warmer
            .warm_street(source_id, settlement, street, cancel.clone())
            .await
        {
            Ok(true) => any_warmed = true,
            Ok(false) => {}
            Err(AssistantError::Cancelled) if cancel.is_cancelled() => {
                return Err(AssistantError::Cancelled);
            }
            Err(_) => {}
        }
    }
    if !any_warmed || uncached_exact.len() != 1 {
        return Ok(result);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(AssistantError::Cancelled),
        () = tokio::time::sleep(Duration::from_millis(1200)) => {}
    }
    let retried = mcp.call("search_addresses", arguments, cancel).await?;
    let has_matches = try_tool_data(&retried)
        .and_then(|d| {
            d.get("matches")
                .and_then(Value::as_array)
                .map(|m| !m.is_empty())
        })
        .unwrap_or(false);
    if has_matches {
        Ok(retried)
    } else {
        Ok(result)
    }
}
