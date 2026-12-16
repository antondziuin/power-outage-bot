use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use http::StatusCode;
use parking_lot::RwLock;
use regex::Regex;
use reqwest::multipart::{Form, Part};
use reqwest::redirect::Policy;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::clock::{Clock, SystemClock};
use crate::error::SendGateError;
use crate::http_util::{
    encode_uri_component, parse_retry_after_headers, read_bounded_body, sha256_upper_hex,
    BoundedReadError,
};
use crate::logging::{AuditResponseMeta, RequestResponseAuditLogger};
use crate::telegram::block_registry::{BlockedRecipientObserver, TelegramRecipientBlockRegistry};
use crate::telegram::photo_cache::PhotoFileIdCache;
use crate::telegram::photo_queue::{PhotoDeliveryCanceled, TelegramPhotoDeliveryQueue};
use crate::telegram::send_gate::{
    read_retry_after_parts, TelegramSendGate, TelegramSendGateConfig,
};
use crate::telegram::types::{
    publication_superseded_result, InlineKeyboardButton, SendLane, TelegramApiResult,
    TelegramChatInfo, TelegramChatMemberCountInfo, TelegramChatMemberInfo, TelegramForumTopicInfo,
    TelegramHttpResponse, TelegramMeInfo, TelegramPollingResult, TelegramUpdateDto,
};

/// Default Telegram Bot API base URL.
pub const DEFAULT_TELEGRAM_API_BASE_URL: &str = "https://api.telegram.org";
/// Maximum body size accepted for `sendChatAction` (`typing`), matching `TelegramApiClient.cs:75`.
const TYPING_MAX_RESPONSE_BYTES: usize = 4096;
/// Maximum response size accepted for standard Telegram Bot API calls (16 MiB safety bound).
const DEFAULT_TELEGRAM_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Exact URL-encoded `allowed_updates` filter (excluding WidgetsBeta per ADR-004).
const POLLING_ALLOWED_UPDATES: &str =
    "%5B%22message%22%2C%22channel_post%22%2C%22edited_channel_post%22%2C%22callback_query%22%2C%22my_chat_member%22%5D";

static HTML_ANCHOR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?is)<a\s+href="([^"]*)"[^>]*>(.*?)</a>"#).ok());

static HTML_TELEGRAM_TAGS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?is)</?(?:b|strong|i|em|u|ins|s|strike|del|code|pre|a|tg-spoiler|span|blockquote)\b[^>]*>",
    )
    .ok()
});

/// Callback checking whether a chat is currently within its configured quiet hours
/// (so outgoing messages set `disable_notification = true`).
pub type QuietChatPredicate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Error returned when a Telegram Bot API call is canceled by the caller's `CancellationToken`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Telegram request canceled by caller.")]
pub struct TelegramCanceled;

impl From<PhotoDeliveryCanceled> for TelegramCanceled {
    fn from(_: PhotoDeliveryCanceled) -> Self {
        Self
    }
}

/// Optional flags for [`TelegramApiClient::send_text_message`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendTextOptions {
    pub remove_reply_keyboard: bool,
    pub reply_to_message_id: Option<i32>,
    pub message_thread_id: Option<i32>,
    pub disable_notification: Option<bool>,
}

/// Request parameters for [`TelegramApiClient::edit_inline_keyboard_message`].
#[derive(Debug, Clone, Copy)]
pub struct EditInlineKeyboardRequest<'a> {
    pub chat_id: i64,
    pub message_id: i32,
    pub text: &'a str,
    pub rows: &'a [Vec<InlineKeyboardButton>],
}

/// Request parameters for [`TelegramApiClient::copy_message`].
#[derive(Debug, Clone, Copy)]
pub struct CopyMessageRequest<'a> {
    pub to_chat_id: &'a str,
    pub from_chat_id: &'a str,
    pub message_id: i32,
    pub rows: Option<&'a [Vec<InlineKeyboardButton>]>,
    pub message_thread_id: Option<i32>,
}

/// Request parameters for [`TelegramApiClient::send_document`].
#[derive(Debug, Clone)]
pub struct SendDocumentRequest<'a> {
    pub chat_id: &'a str,
    pub document_bytes: Vec<u8>,
    pub file_name: &'a str,
    pub caption: Option<&'a str>,
    pub message_thread_id: Option<i32>,
}

/// Request parameters for [`TelegramApiClient::send_photo`] and [`TelegramApiClient::send_publication_photo`].
#[derive(Debug, Clone, Copy)]
pub struct SendPhotoRequest<'a> {
    pub chat_id: &'a str,
    pub image_bytes: &'a [u8],
    pub caption: &'a str,
    pub file_name: &'a str,
    pub reply_to_message_id: Option<i32>,
    pub message_thread_id: Option<i32>,
    pub disable_notification: Option<bool>,
}

/// An existing schedule may be a photo or a plain text fallback.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleMessageEdit<'a> {
    pub chat_id: &'a str,
    pub message_id: i32,
    pub body: &'a str,
    pub as_text: bool,
}

/// Request parameters for [`TelegramApiClient::edit_photo`].
#[derive(Debug, Clone)]
pub struct EditPhotoRequest<'a> {
    pub chat_id: &'a str,
    pub message_id: i32,
    pub image_bytes: Vec<u8>,
    pub caption: &'a str,
    pub file_name: &'a str,
}

/// Request parameters for [`TelegramApiClient::send_web_app_button_message`] and
/// [`TelegramApiClient::send_inline_web_app_button_message`].
#[derive(Debug, Clone, Copy)]
pub struct WebAppButtonMessage<'a> {
    pub chat_id: i64,
    pub text: &'a str,
    pub button_text: &'a str,
    pub web_app_url: &'a str,
}

/// Request parameters for [`TelegramApiClient::send_reply_keyboard_message`].
#[derive(Debug, Clone, Copy)]
pub struct ReplyKeyboardMessage<'a> {
    pub chat_id: i64,
    pub text: &'a str,
    pub buttons: &'a [String],
    pub one_time_keyboard: bool,
}

#[derive(Clone, Copy)]
struct SendJsonOptions<'a> {
    can_send: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    fixed_message_id: Option<i32>,
    track_explicit_rejection: bool,
    lane: SendLane,
}

impl SendJsonOptions<'_> {
    fn new(lane: SendLane) -> Self {
        Self {
            can_send: None,
            fixed_message_id: None,
            track_explicit_rejection: false,
            lane,
        }
    }
}

/// Default timeout applied to direct Telegram metadata `GET` calls (`getMe`, `getChat`, etc.).
const DEFAULT_METADATA_GET_TIMEOUT: Duration = Duration::from_secs(30);
/// Extra margin added to Telegram long-polling `timeout` seconds for the local HTTP deadline.
const POLLING_DEADLINE_BUFFER_SECS: u64 = 30;

/// Configuration for [`TelegramApiClient`].
#[derive(Debug, Clone)]
pub struct TelegramApiClientConfig {
    pub api_base_url: String,
    pub schedule_delivery_concurrency: usize,
    pub schedule_delivery_queue_capacity: usize,
    pub send_gate: TelegramSendGateConfig,
    pub audit_logging_enabled: bool,
    pub metadata_timeout: Duration,
}

impl Default for TelegramApiClientConfig {
    fn default() -> Self {
        Self {
            api_base_url: DEFAULT_TELEGRAM_API_BASE_URL.to_owned(),
            schedule_delivery_concurrency: 4,
            schedule_delivery_queue_capacity: 128,
            send_gate: TelegramSendGateConfig::default(),
            audit_logging_enabled: false,
            metadata_timeout: DEFAULT_METADATA_GET_TIMEOUT,
        }
    }
}

/// Asynchronous Telegram Bot API client faithfully porting `TelegramApiClient.cs`,
/// `TelegramApiClient.PhotoCache.cs`, and `TelegramApiClient.Recipients.cs`
/// (excluding WidgetsBeta per ADR-004).
///
/// Transport security invariants:
/// - Connects DIRECTLY to Telegram (NEVER routed through `ProviderProxy`, so bot tokens
///   never touch the provider proxy facade).
/// - `send_typing_action` uses a dedicated no-redirect client, 2s timeout, 4 KiB response cap,
///   bypasses `TelegramSendGate`, and never retains response bodies or token-bearing URLs.
/// - All outgoing messages pass through `TelegramRecipientBlockRegistry` (403 suppression +
///   generation fencing) and `TelegramSendGate` (dual-lane 28/8 sliding 1s window + 429 retry).
/// - All photos pass through `TelegramPhotoDeliveryQueue` (per-chat FIFO + global concurrency)
///   and the 2048-entry `PhotoFileIdCache` with conditional eviction on invalid `file_id`.
pub struct TelegramApiClient {
    http: reqwest::Client,
    chat_action_http: reqwest::Client,
    api_base_url: String,
    send_gate: Arc<TelegramSendGate>,
    private_recipients: Arc<TelegramRecipientBlockRegistry>,
    photo_deliveries: Arc<TelegramPhotoDeliveryQueue>,
    photo_cache: Arc<PhotoFileIdCache>,
    quiet_chat: RwLock<Option<QuietChatPredicate>>,
    audit_logger: RequestResponseAuditLogger,
    metadata_timeout: Duration,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for TelegramApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramApiClient")
            .field("api_base_url", &self.api_base_url)
            .field("send_gate", &self.send_gate)
            .field("private_recipients", &self.private_recipients)
            .field("photo_deliveries", &self.photo_deliveries)
            .field("photo_cache", &self.photo_cache)
            .field("metadata_timeout", &self.metadata_timeout)
            .finish()
    }
}

impl TelegramApiClient {
    /// Builds a direct (non-`ProviderProxy`) Telegram Bot API client with redirects disabled
    /// and explicit connect/request timeouts matching .NET `HttpClient` bounds.
    pub fn new(config: TelegramApiClientConfig) -> Result<Self, anyhow::Error> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(100))
            .build()?;
        let chat_action_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(2))
            .build()?;
        Self::with_clients(http, chat_action_http, config, SystemClock::shared())
    }

    /// Builds a `TelegramApiClient` with caller-supplied `reqwest::Client` instances and clock.
    pub fn with_clients(
        http: reqwest::Client,
        chat_action_http: reqwest::Client,
        config: TelegramApiClientConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, anyhow::Error> {
        let send_gate = Arc::new(TelegramSendGate::with_clock(
            config.send_gate,
            Arc::clone(&clock),
        )?);
        let private_recipients = Arc::new(TelegramRecipientBlockRegistry::new());
        let recipients_for_queue = Arc::clone(&private_recipients);
        let recipient_check = Arc::new(move |bot_key: &str, chat: &str| {
            recipients_for_queue.failure_for_bot_key(bot_key, chat)
        });
        let photo_deliveries = Arc::new(TelegramPhotoDeliveryQueue::with_clock(
            config.schedule_delivery_concurrency,
            config.schedule_delivery_queue_capacity,
            Some(recipient_check),
            Arc::clone(&clock),
        ));
        Ok(Self {
            http,
            chat_action_http,
            api_base_url: config.api_base_url.trim_end_matches('/').to_owned(),
            send_gate,
            private_recipients,
            photo_deliveries,
            photo_cache: Arc::new(PhotoFileIdCache::default()),
            quiet_chat: RwLock::new(None),
            audit_logger: RequestResponseAuditLogger::new(config.audit_logging_enabled),
            metadata_timeout: if config.metadata_timeout.is_zero() {
                DEFAULT_METADATA_GET_TIMEOUT
            } else {
                config.metadata_timeout
            },
            clock,
        })
    }

    /// Returns a lightweight view pinned to a specific [`SendLane`].
    pub fn in_lane(&self, lane: SendLane) -> TelegramLaneClient<'_> {
        TelegramLaneClient { client: self, lane }
    }

    /// Registers the quiet-hours predicate used to set `disable_notification` on outgoing posts.
    pub fn set_quiet_chat_predicate(&self, predicate: Option<QuietChatPredicate>) {
        *self.quiet_chat.write() = predicate;
    }

    /// Registers an observer invoked when a private recipient transitions to blocked (403).
    pub fn on_private_recipient_blocked(&self, observer: BlockedRecipientObserver) {
        self.private_recipients.add_blocked_observer(observer);
    }

    pub fn is_private_recipient_blocked(&self, bot_token: &str, chat_id: i64) -> bool {
        self.private_recipients.is_blocked(bot_token, chat_id)
    }

    pub fn restore_private_recipient_blocked(&self, bot_token: &str, chat_id: i64) {
        self.private_recipients.restore(bot_token, chat_id);
    }

    pub fn clear_private_recipient_blocked(&self, bot_token: &str, chat_id: i64) {
        self.private_recipients.clear(bot_token, chat_id);
    }

    fn is_quiet(&self, chat_id: &str) -> bool {
        let pred = self.quiet_chat.read().clone();
        pred.is_some_and(|f| f(chat_id.trim()))
    }

    fn build_url(&self, bot_token: &str, method: &str, query: Option<&str>) -> String {
        match query {
            Some(q) if !q.trim().is_empty() => {
                format!("{}/bot{bot_token}/{method}?{q}", self.api_base_url)
            }
            _ => format!("{}/bot{bot_token}/{method}", self.api_base_url),
        }
    }

    /// No request audit for either Telegram file URL. Both contain the bot token.
    pub async fn download_voice(&self, bot_token: &str, file_id: &str) -> Option<Vec<u8>> {
        const MAX: usize = 2 * 1024 * 1024;
        if file_id.is_empty() || file_id.len() > 512 {
            return None;
        }
        let cancel = CancellationToken::new();
        let meta = self
            .http
            .post(self.build_url(bot_token, "getFile", None))
            .json(&json!({"file_id":file_id}))
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let bytes = read_bounded_body(meta, 16384, &cancel, None).await.ok()?;
        let body: Value = serde_json::from_slice(&bytes).ok()?;
        let file = &body["result"];
        if body["ok"] != true
            || file["file_id"] != file_id
            || file["file_size"].as_u64().is_some_and(|s| s > MAX as u64)
        {
            return None;
        }
        let path = file["file_path"].as_str()?;
        if path.len() > 300
            || !path.split('/').all(|p| {
                !p.is_empty()
                    && p != "."
                    && p != ".."
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return None;
        }
        let url = format!("{}/file/bot{bot_token}/{path}", self.api_base_url);
        let response = self
            .http
            .get(url)
            .timeout(Duration::from_secs(7))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let audio = read_bounded_body(response, MAX, &cancel, None).await.ok()?;
        (audio.starts_with(b"OggS") && audio.get(28..36) == Some(b"OpusHead")).then_some(audio)
    }

    /// Sends a best-effort `typing` chat action with a 2-second deadline, 4 KiB body cap,
    /// no `TelegramSendGate`, and private-recipient block enforcement.
    pub async fn send_typing_action(
        &self,
        bot_token: &str,
        chat_id: i64,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if cancel.is_cancelled() {
            return Err(TelegramCanceled);
        }
        if bot_token.trim().is_empty() || chat_id <= 0 {
            return Ok(TelegramApiResult::failed(
                None,
                Some("typing_unavailable".to_owned()),
                None,
                false,
            ));
        }

        let chat_str = chat_id.to_string();
        let generation = self
            .private_recipients
            .capture_generation(bot_token, Some(&chat_str));
        if self.private_recipients.is_blocked(bot_token, chat_id) {
            return Ok(TelegramRecipientBlockRegistry::blocked_result());
        }

        let url = self.build_url(bot_token, "sendChatAction", None);
        let payload = json!({
            "chat_id": chat_str,
            "action": "typing"
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);

        let send_fut = self.chat_action_http.post(&url).json(&payload).send();

        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TelegramCanceled),
            _ = tokio::time::sleep_until(deadline) => {
                return Ok(TelegramApiResult::failed(
                    None,
                    Some("typing_unavailable".to_owned()),
                    None,
                    false,
                ));
            }
            res = send_fut => match res {
                Ok(resp) => resp,
                Err(_) => {
                    if cancel.is_cancelled() {
                        return Err(TelegramCanceled);
                    }
                    return Ok(TelegramApiResult::failed(
                        None,
                        Some("typing_unavailable".to_owned()),
                        None,
                        false,
                    ));
                }
            }
        };

        let status = response.status();
        let bytes =
            match read_bounded_body(response, TYPING_MAX_RESPONSE_BYTES, &cancel, Some(deadline))
                .await
            {
                Ok(b) => b,
                Err(BoundedReadError::Canceled) => return Err(TelegramCanceled),
                Err(_) => {
                    return Ok(TelegramApiResult::failed(
                        Some(status.as_u16()),
                        Some("typing_unavailable".to_owned()),
                        None,
                        false,
                    ));
                }
            };

        if status == StatusCode::FORBIDDEN {
            let body_text = String::from_utf8_lossy(&bytes);
            if self.private_recipients.observe_forbidden(
                bot_token,
                Some(&chat_str),
                &body_text,
                generation,
            ) {
                return Ok(publication_superseded_result());
            }
            if self.private_recipients.is_blocked(bot_token, chat_id) {
                return Ok(TelegramRecipientBlockRegistry::blocked_result());
            }
        }

        if !status.is_success() {
            return Ok(TelegramApiResult::failed(
                Some(status.as_u16()),
                Some("typing_unavailable".to_owned()),
                None,
                false,
            ));
        }

        let parsed_ok = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .is_some_and(|v| {
                v.get("ok").and_then(Value::as_bool) == Some(true)
                    && v.get("result").and_then(Value::as_bool) == Some(true)
            });

        if parsed_ok {
            Ok(TelegramApiResult::ok(Some(status.as_u16()), None, None))
        } else {
            Ok(TelegramApiResult::failed(
                Some(status.as_u16()),
                Some("typing_unavailable".to_owned()),
                None,
                false,
            ))
        }
    }

    /// Convenience wrapper over [`Self::poll_updates`] returning only the sorted updates list.
    pub async fn get_updates(
        &self,
        bot_token: &str,
        offset: i64,
        timeout_seconds: i32,
        cancel: CancellationToken,
    ) -> Result<Vec<TelegramUpdateDto>, TelegramCanceled> {
        Ok(self
            .poll_updates(bot_token, offset, timeout_seconds, cancel)
            .await?
            .updates)
    }

    /// Polls `getUpdates` without ever exposing response bodies, tokens, or URLs in results.
    pub async fn poll_updates(
        &self,
        bot_token: &str,
        offset: i64,
        timeout_seconds: i32,
        cancel: CancellationToken,
    ) -> Result<TelegramPollingResult, TelegramCanceled> {
        if cancel.is_cancelled() {
            return Err(TelegramCanceled);
        }
        if bot_token.trim().is_empty() {
            return Ok(TelegramPollingResult::failed(
                None,
                "bot_token_missing",
                None,
            ));
        }

        let timeout = timeout_seconds.clamp(1, 60);
        let poll_deadline = tokio::time::Instant::now()
            + Duration::from_secs(
                u64::try_from(timeout)
                    .unwrap_or(20)
                    .saturating_add(POLLING_DEADLINE_BUFFER_SECS),
            );
        let query =
            format!("offset={offset}&timeout={timeout}&allowed_updates={POLLING_ALLOWED_UPDATES}");
        let url = self.build_url(bot_token, "getUpdates", Some(&query));
        let started =
            self.audit_logger
                .log_request("GET", &url, &http::HeaderMap::new(), None, || None);

        let send_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.audit_logger.log_canceled("GET", &url, started);
                return Err(TelegramCanceled);
            }
            _ = tokio::time::sleep_until(poll_deadline) => {
                self.audit_logger.log_failure("GET", &url, started, "TimeoutError");
                return Ok(TelegramPollingResult::failed(None, "request_failed", None));
            }
            res = self.http.get(&url).send() => res,
        };

        let response = match send_res {
            Ok(r) => r,
            Err(_) => {
                if cancel.is_cancelled() {
                    self.audit_logger.log_canceled("GET", &url, started);
                    return Err(TelegramCanceled);
                }
                self.audit_logger
                    .log_failure("GET", &url, started, "HttpRequestError");
                return Ok(TelegramPollingResult::failed(None, "request_failed", None));
            }
        };

        let status = response.status();
        let headers = response.headers().clone();
        let bytes = match read_bounded_body(
            response,
            DEFAULT_TELEGRAM_MAX_RESPONSE_BYTES,
            &cancel,
            Some(poll_deadline),
        )
        .await
        {
            Ok(b) => b,
            Err(BoundedReadError::Canceled) => {
                self.audit_logger.log_canceled("GET", &url, started);
                return Err(TelegramCanceled);
            }
            Err(BoundedReadError::Timeout) => {
                self.audit_logger
                    .log_failure("GET", &url, started, "TimeoutError");
                return Ok(TelegramPollingResult::failed(None, "request_failed", None));
            }
            Err(_) => {
                self.audit_logger
                    .log_failure("GET", &url, started, "BodyReadError");
                return Ok(TelegramPollingResult::failed(None, "request_failed", None));
            }
        };

        self.audit_logger.log_response(
            AuditResponseMeta {
                method: "GET",
                uri: &url,
                status_code: status.as_u16(),
                started,
            },
            &headers,
            None,
            || None,
        );

        let body_str = String::from_utf8_lossy(&bytes);
        let doc = serde_json::from_str::<Value>(&body_str).ok();
        let header_retry = parse_retry_after_headers(&headers, self.clock.now_utc());
        let retry_after = read_retry_after_parts(doc.as_ref(), header_retry);

        if !status.is_success() {
            return Ok(TelegramPollingResult::failed(
                Some(status.as_u16()),
                "http_error",
                retry_after,
            ));
        }

        let Some(root) = doc.as_ref().and_then(Value::as_object) else {
            return Ok(TelegramPollingResult::failed(
                Some(status.as_u16()),
                "invalid_response",
                retry_after,
            ));
        };
        if root.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(TelegramPollingResult::failed(
                Some(status.as_u16()),
                "invalid_response",
                retry_after,
            ));
        }
        let Some(updates_arr) = root.get("result").and_then(Value::as_array) else {
            return Ok(TelegramPollingResult::failed(
                Some(status.as_u16()),
                "invalid_response",
                retry_after,
            ));
        };

        let mut updates = Vec::with_capacity(updates_arr.len());
        for item in updates_arr {
            if !item.is_object() {
                return Ok(TelegramPollingResult::failed(
                    Some(status.as_u16()),
                    "invalid_response",
                    retry_after,
                ));
            }
            match serde_json::from_value::<TelegramUpdateDto>(item.clone()) {
                Ok(dto) => updates.push(dto),
                Err(_) => {
                    return Ok(TelegramPollingResult::failed(
                        Some(status.as_u16()),
                        "invalid_response",
                        retry_after,
                    ));
                }
            }
        }
        updates.sort_by_key(|u| u.update_id);

        Ok(TelegramPollingResult::ok(updates, status.as_u16()))
    }

    /// Sends an HTML text message with automatic plain-text fallback on Telegram HTML parse errors.
    pub async fn send_text_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        text: &str,
        options: SendTextOptions,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        self.send_text_checked(bot_token, chat_id, text, options, lane, cancel, None)
            .await
    }

    /// The guard runs inside the send gate, including a delayed retry or HTML fallback.
    #[expect(
        clippy::too_many_arguments,
        reason = "Same parameters as send_text_message plus the publication guard"
    )]
    pub async fn send_text_checked(
        &self,
        bot_token: &str,
        chat_id: &str,
        text: &str,
        options: SendTextOptions,
        lane: SendLane,
        cancel: CancellationToken,
        can_send: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let url = self.build_url(bot_token, "sendMessage", None);
        let disable_notif = options
            .disable_notification
            .unwrap_or_else(|| self.is_quiet(chat_id));
        let disable_notification = if disable_notif { "true" } else { "false" };
        let mut form: Vec<(String, String)> = vec![
            ("chat_id".to_owned(), chat_id.to_owned()),
            ("text".to_owned(), text.to_owned()),
            ("parse_mode".to_owned(), "HTML".to_owned()),
            ("disable_web_page_preview".to_owned(), "true".to_owned()),
            (
                "disable_notification".to_owned(),
                disable_notification.to_owned(),
            ),
        ];
        if options.remove_reply_keyboard {
            form.push((
                "reply_markup".to_owned(),
                r#"{"remove_keyboard":true}"#.to_owned(),
            ));
        }
        if let Some(reply) = optional_reply_parameters(options.reply_to_message_id) {
            form.push(("reply_parameters".to_owned(), reply));
        }
        if let Some(thread_id) = options.message_thread_id.filter(|&id| id > 0) {
            form.push(("message_thread_id".to_owned(), thread_id.to_string()));
        }

        let response = match self
            .post_form_checked(
                bot_token,
                &url,
                Some(chat_id),
                &form,
                lane,
                cancel.clone(),
                can_send,
            )
            .await
        {
            Ok(resp) => resp,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramApiResult::failed(None, Some(msg), None, false));
            }
        };

        if response.status.is_success() && is_telegram_ok(&response.body) {
            return Ok(TelegramApiResult::ok(
                Some(response.status.as_u16()),
                try_extract_message_id(&response.body),
                Some(response.body),
            ));
        }

        // Unescaped user or supplier text must not drop the notification.
        if response.status == StatusCode::BAD_REQUEST
            && extract_telegram_description(&response.body)
                .to_ascii_lowercase()
                .contains("can't parse entities")
        {
            let mut plain_form: Vec<(String, String)> = form
                .into_iter()
                .filter(|(k, _)| k != "parse_mode")
                .collect();
            for (k, v) in &mut plain_form {
                if k == "text" {
                    *v = html_to_plain_text(text);
                }
            }

            let plain_response = match self
                .post_form_checked(
                    bot_token,
                    &url,
                    Some(chat_id),
                    &plain_form,
                    lane,
                    cancel,
                    can_send,
                )
                .await
            {
                Ok(resp) => resp,
                Err(PostError::Canceled) => return Err(TelegramCanceled),
                Err(PostError::Failed(msg)) => {
                    return Ok(TelegramApiResult::failed(None, Some(msg), None, false));
                }
            };

            if plain_response.status.is_success() && is_telegram_ok(&plain_response.body) {
                return Ok(TelegramApiResult::ok(
                    Some(plain_response.status.as_u16()),
                    try_extract_message_id(&plain_response.body),
                    Some(plain_response.body),
                ));
            }

            let explicit = is_explicit_telegram_rejection(&plain_response.body);
            let desc = extract_telegram_description(&plain_response.body);
            return Ok(TelegramApiResult::failed(
                Some(plain_response.status.as_u16()),
                Some(desc),
                Some(plain_response.body),
                explicit,
            ));
        }

        let explicit = is_explicit_telegram_rejection(&response.body);
        let desc = extract_telegram_description(&response.body);
        Ok(TelegramApiResult::failed(
            Some(response.status.as_u16()),
            Some(desc),
            Some(response.body),
            explicit,
        ))
    }

    pub async fn send_web_app_button_message(
        &self,
        bot_token: &str,
        message: WebAppButtonMessage<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let chat_str = message.chat_id.to_string();
        let label = if message.button_text.trim().is_empty() {
            "Вказати адресу"
        } else {
            message.button_text.trim()
        };
        let payload = json!({
            "chat_id": chat_str,
            "disable_notification": self.is_quiet(&chat_str),
            "text": message.text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {
                "keyboard": [[{
                    "text": label,
                    "web_app": { "url": message.web_app_url.trim() }
                }]],
                "resize_keyboard": true,
                "one_time_keyboard": false
            }
        });
        let url = self.build_url(bot_token, "sendMessage", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(&chat_str),
            &payload,
            SendJsonOptions::new(lane),
            cancel,
        )
        .await
    }

    pub async fn send_inline_web_app_button_message(
        &self,
        bot_token: &str,
        message: WebAppButtonMessage<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let chat_str = message.chat_id.to_string();
        let label = if message.button_text.trim().is_empty() {
            "Вказати адресу"
        } else {
            message.button_text.trim()
        };
        let payload = json!({
            "chat_id": chat_str,
            "disable_notification": self.is_quiet(&chat_str),
            "text": message.text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {
                "inline_keyboard": [[{
                    "text": label,
                    "web_app": { "url": message.web_app_url.trim() }
                }]]
            }
        });
        let url = self.build_url(bot_token, "sendMessage", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(&chat_str),
            &payload,
            SendJsonOptions::new(lane),
            cancel,
        )
        .await
    }

    pub async fn set_chat_web_app_menu_button(
        &self,
        bot_token: &str,
        chat_id: i64,
        button_text: &str,
        web_app_url: &str,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let chat_str = chat_id.to_string();
        let label = if button_text.trim().is_empty() {
            "Вказати адресу"
        } else {
            button_text.trim()
        };
        let payload = json!({
            "chat_id": chat_str,
            "menu_button": {
                "type": "web_app",
                "text": label,
                "web_app": { "url": web_app_url.trim() }
            }
        });
        let url = self.build_url(bot_token, "setChatMenuButton", None);
        self.send_json_no_message_id(bot_token, &url, Some(&chat_str), &payload, lane, cancel)
            .await
    }

    pub async fn reset_chat_menu_button_to_default(
        &self,
        bot_token: &str,
        chat_id: i64,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let chat_str = chat_id.to_string();
        let payload = json!({
            "chat_id": chat_str,
            "menu_button": { "type": "default" }
        });
        let url = self.build_url(bot_token, "setChatMenuButton", None);
        self.send_json_no_message_id(bot_token, &url, Some(&chat_str), &payload, lane, cancel)
            .await
    }

    fn command_menu() -> Value {
        // Old commands remain routable, but each menu action has a single entry.
        json!({
            "commands": [
                { "command": "start", "description": "Головне меню" },
                { "command": "schedule", "description": "Мої графіки" },
                { "command": "add", "description": "Додати графік" },
                { "command": "ask", "description": "GPT-помічник" },
                { "command": "settings", "description": "Ще" },
                { "command": "help", "description": "Допомога" },
                { "command": "cancel", "description": "Скасувати поточну дію" }
            ]
        })
    }

    pub async fn set_my_commands(
        &self,
        bot_token: &str,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if bot_token.trim().is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("BotToken is empty.".to_owned()),
                None,
                false,
            ));
        }
        let payload = Self::command_menu();
        let url = self.build_url(bot_token, "setMyCommands", None);
        self.send_json_no_message_id(bot_token, &url, None, &payload, lane, cancel)
            .await
    }

    pub async fn send_reply_keyboard_message(
        &self,
        bot_token: &str,
        message: ReplyKeyboardMessage<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let chat_str = message.chat_id.to_string();
        let mut labels: Vec<String> = Vec::new();
        for btn in message.buttons {
            let trimmed = btn.trim();
            if !trimmed.is_empty() && !labels.iter().any(|existing| existing == trimmed) {
                labels.push(trimmed.to_owned());
            }
        }
        if labels.is_empty() {
            return self
                .send_text_message(
                    bot_token,
                    &chat_str,
                    message.text,
                    SendTextOptions::default(),
                    lane,
                    cancel,
                )
                .await;
        }

        let keyboard_rows: Vec<Vec<Value>> = labels
            .chunks(2)
            .map(|row| row.iter().map(|label| json!({ "text": label })).collect())
            .collect();

        let payload = json!({
            "chat_id": chat_str,
            "disable_notification": self.is_quiet(&chat_str),
            "text": message.text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {
                "keyboard": keyboard_rows,
                "resize_keyboard": true,
                "one_time_keyboard": message.one_time_keyboard
            }
        });
        let url = self.build_url(bot_token, "sendMessage", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(&chat_str),
            &payload,
            SendJsonOptions::new(lane),
            cancel,
        )
        .await
    }

    pub async fn send_inline_keyboard_message(
        &self,
        bot_token: &str,
        chat_id: i64,
        text: &str,
        rows: &[Vec<InlineKeyboardButton>],
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let chat_str = chat_id.to_string();
        let Some(inline_keyboard) = build_inline_keyboard(rows) else {
            return self
                .send_text_message(
                    bot_token,
                    &chat_str,
                    text,
                    SendTextOptions::default(),
                    lane,
                    cancel,
                )
                .await;
        };

        let payload = json!({
            "chat_id": chat_str,
            "disable_notification": self.is_quiet(&chat_str),
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {
                "inline_keyboard": inline_keyboard
            }
        });
        let url = self.build_url(bot_token, "sendMessage", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(&chat_str),
            &payload,
            SendJsonOptions::new(lane),
            cancel,
        )
        .await
    }

    pub async fn edit_inline_keyboard_message(
        &self,
        bot_token: &str,
        request: EditInlineKeyboardRequest<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let Some(inline_keyboard) = build_inline_keyboard(request.rows) else {
            return Ok(TelegramApiResult::failed(
                None,
                Some("Inline keyboard is empty.".to_owned()),
                None,
                false,
            ));
        };
        let chat_str = request.chat_id.to_string();
        let payload = json!({
            "chat_id": chat_str,
            "message_id": request.message_id,
            "text": request.text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {
                "inline_keyboard": inline_keyboard
            }
        });
        let url = self.build_url(bot_token, "editMessageText", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(&chat_str),
            &payload,
            SendJsonOptions {
                fixed_message_id: Some(request.message_id),
                ..SendJsonOptions::new(lane)
            },
            cancel,
        )
        .await
    }

    pub async fn answer_callback_query(
        &self,
        bot_token: &str,
        callback_query_id: &str,
        text: Option<&str>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if callback_query_id.trim().is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("callbackQueryId is empty.".to_owned()),
                None,
                false,
            ));
        }

        let mut form = vec![(
            "callback_query_id".to_owned(),
            callback_query_id.trim().to_owned(),
        )];
        if let Some(t) = text.map(str::trim).filter(|t| !t.is_empty()) {
            form.push(("text".to_owned(), t.to_owned()));
            form.push(("show_alert".to_owned(), "false".to_owned()));
        }

        let url = self.build_url(bot_token, "answerCallbackQuery", None);
        match self
            .post_form(bot_token, &url, None, &form, lane, cancel)
            .await
        {
            Ok(resp) if resp.status.is_success() && is_telegram_ok(&resp.body) => Ok(
                TelegramApiResult::ok(Some(resp.status.as_u16()), None, Some(resp.body)),
            ),
            Ok(resp) => Ok(TelegramApiResult::failed(
                Some(resp.status.as_u16()),
                Some(extract_telegram_description(&resp.body)),
                Some(resp.body),
                false,
            )),
            Err(PostError::Canceled) => Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                Ok(TelegramApiResult::failed(None, Some(msg), None, false))
            }
        }
    }

    pub async fn remove_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if message_id <= 0 {
            return Ok(TelegramApiResult::failed(
                None,
                Some("messageId is invalid.".to_owned()),
                None,
                false,
            ));
        }
        let payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reply_markup": { "inline_keyboard": [] }
        });
        let url = self.build_url(bot_token, "editMessageReplyMarkup", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(chat_id),
            &payload,
            SendJsonOptions {
                fixed_message_id: Some(message_id),
                ..SendJsonOptions::new(lane)
            },
            cancel,
        )
        .await
    }

    pub async fn replace_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        rows: &[Vec<InlineKeyboardButton>],
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if message_id <= 0 {
            return Ok(TelegramApiResult::failed(
                None,
                Some("messageId is invalid.".to_owned()),
                None,
                false,
            ));
        }
        let Some(inline_keyboard) = build_inline_keyboard(rows) else {
            return Ok(TelegramApiResult::failed(
                None,
                Some("Inline keyboard is empty.".to_owned()),
                None,
                false,
            ));
        };
        let payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reply_markup": { "inline_keyboard": inline_keyboard }
        });
        let url = self.build_url(bot_token, "editMessageReplyMarkup", None);
        self.send_json_message(
            bot_token,
            &url,
            Some(chat_id),
            &payload,
            SendJsonOptions {
                fixed_message_id: Some(message_id),
                ..SendJsonOptions::new(lane)
            },
            cancel,
        )
        .await
    }

    pub async fn copy_message(
        &self,
        bot_token: &str,
        request: CopyMessageRequest<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if request.to_chat_id.trim().is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("toChatId is empty.".to_owned()),
                None,
                false,
            ));
        }
        if request.from_chat_id.trim().is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("fromChatId is empty.".to_owned()),
                None,
                false,
            ));
        }
        if request.message_id <= 0 {
            return Ok(TelegramApiResult::failed(
                None,
                Some("messageId is invalid.".to_owned()),
                None,
                false,
            ));
        }

        let trimmed_to = request.to_chat_id.trim();
        let mut form = vec![
            ("chat_id".to_owned(), trimmed_to.to_owned()),
            (
                "from_chat_id".to_owned(),
                request.from_chat_id.trim().to_owned(),
            ),
            ("message_id".to_owned(), request.message_id.to_string()),
            (
                "disable_notification".to_owned(),
                if self.is_quiet(trimmed_to) {
                    "true"
                } else {
                    "false"
                }
                .to_owned(),
            ),
        ];
        if let Some(thread_id) = request.message_thread_id.filter(|&id| id > 0) {
            form.push(("message_thread_id".to_owned(), thread_id.to_string()));
        }
        if let Some(r) = request.rows {
            let Some(inline_keyboard) = build_inline_keyboard(r) else {
                return Ok(TelegramApiResult::failed(
                    None,
                    Some("Inline keyboard is empty.".to_owned()),
                    None,
                    false,
                ));
            };
            let markup = json!({ "inline_keyboard": inline_keyboard }).to_string();
            form.push(("reply_markup".to_owned(), markup));
        }

        let url = self.build_url(bot_token, "copyMessage", None);
        match self
            .post_form(bot_token, &url, Some(trimmed_to), &form, lane, cancel)
            .await
        {
            Ok(resp) if resp.status.is_success() && is_telegram_ok(&resp.body) => {
                Ok(TelegramApiResult::ok(
                    Some(resp.status.as_u16()),
                    try_extract_message_id(&resp.body),
                    Some(resp.body),
                ))
            }
            Ok(resp) => Ok(TelegramApiResult::failed(
                Some(resp.status.as_u16()),
                Some(extract_telegram_description(&resp.body)),
                Some(resp.body),
                false,
            )),
            Err(PostError::Canceled) => Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                Ok(TelegramApiResult::failed(None, Some(msg), None, false))
            }
        }
    }

    pub async fn delete_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let form = vec![
            ("chat_id".to_owned(), chat_id.to_owned()),
            ("message_id".to_owned(), message_id.to_string()),
        ];
        let url = self.build_url(bot_token, "deleteMessage", None);
        match self
            .post_form(bot_token, &url, Some(chat_id), &form, lane, cancel)
            .await
        {
            Ok(resp) if resp.status.is_success() && is_telegram_ok(&resp.body) => Ok(
                TelegramApiResult::ok(Some(resp.status.as_u16()), None, Some(resp.body)),
            ),
            Ok(resp) => Ok(TelegramApiResult::failed(
                Some(resp.status.as_u16()),
                Some(extract_telegram_description(&resp.body)),
                Some(resp.body),
                false,
            )),
            Err(PostError::Canceled) => Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                Ok(TelegramApiResult::failed(None, Some(msg), None, false))
            }
        }
    }

    pub async fn send_document(
        &self,
        bot_token: &str,
        request: SendDocumentRequest<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        if request.chat_id.trim().is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("chatId is empty.".to_owned()),
                None,
                false,
            ));
        }
        if request.document_bytes.is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("documentBytes are empty.".to_owned()),
                None,
                false,
            ));
        }

        let trimmed_chat = request.chat_id.trim().to_owned();
        let disable_notification = if self.is_quiet(&trimmed_chat) {
            "true"
        } else {
            "false"
        };
        let normalized_name = if request.file_name.trim().is_empty() {
            "history.txt".to_owned()
        } else {
            request.file_name.trim().to_owned()
        };
        let normalized_caption = request
            .caption
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| c.chars().take(1024).collect::<String>());

        let mut form = Form::new()
            .text("chat_id", trimmed_chat.clone())
            .text("disable_notification", disable_notification.to_owned());
        if let Some(thread_id) = request.message_thread_id.filter(|&id| id > 0) {
            form = form.text("message_thread_id", thread_id.to_string());
        }
        if let Some(cap) = normalized_caption {
            form = form.text("caption", cap);
        }
        let file_part = match Part::bytes(request.document_bytes)
            .file_name(normalized_name)
            .mime_str("text/plain")
        {
            Ok(p) => p,
            Err(err) => {
                return Ok(TelegramApiResult::failed(
                    None,
                    Some(err.to_string()),
                    None,
                    false,
                ));
            }
        };
        form = form.part("document", file_part);

        let url = self.build_url(bot_token, "sendDocument", None);
        match self
            .post_multipart(bot_token, &url, Some(&trimmed_chat), form, lane, cancel)
            .await
        {
            Ok(resp) if resp.status.is_success() && is_telegram_ok(&resp.body) => {
                Ok(TelegramApiResult::ok(
                    Some(resp.status.as_u16()),
                    try_extract_message_id(&resp.body),
                    Some(resp.body),
                ))
            }
            Ok(resp) => Ok(TelegramApiResult::failed(
                Some(resp.status.as_u16()),
                Some(extract_telegram_description(&resp.body)),
                Some(resp.body),
                false,
            )),
            Err(PostError::Canceled) => Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                Ok(TelegramApiResult::failed(None, Some(msg), None, false))
            }
        }
    }

    /// Sends a schedule photo through `TelegramPhotoDeliveryQueue` and the 2048-entry `PhotoFileIdCache`.
    pub async fn send_photo(
        &self,
        bot_token: &str,
        request: SendPhotoRequest<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let bot_key = sha256_upper_hex(bot_token.as_bytes());
        self.photo_deliveries
            .execute(
                &bot_key,
                request.chat_id,
                |token| async move {
                    self.send_reusable_photo::<fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>, _>(
                        bot_token, request, lane, None, token,
                    )
                    .await
                },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                cancel,
            )
            .await
            .map_err(Into::into)
    }

    /// Sends a publication photo with a pre-send and pre-reupload `can_send` superseding guard.
    pub async fn send_publication_photo<F, Fut>(
        &self,
        bot_token: &str,
        request: SendPhotoRequest<'_>,
        lane: SendLane,
        can_send: F,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled>
    where
        F: Fn(CancellationToken) -> Fut + Send + Sync,
        Fut: Future<Output = Result<bool, PhotoDeliveryCanceled>> + Send,
    {
        let bot_key = sha256_upper_hex(bot_token.as_bytes());
        let can_send_ref = &can_send;
        self.photo_deliveries
            .execute(
                &bot_key,
                request.chat_id,
                |token| async move {
                    self.send_reusable_photo(bot_token, request, lane, Some(can_send_ref), token)
                        .await
                },
                Some(can_send_ref),
                cancel,
            )
            .await
            .map_err(Into::into)
    }

    async fn send_reusable_photo<F, Fut>(
        &self,
        bot_token: &str,
        request: SendPhotoRequest<'_>,
        lane: SendLane,
        can_send: Option<&F>,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, PhotoDeliveryCanceled>
    where
        F: Fn(CancellationToken) -> Fut + Send + Sync,
        Fut: Future<Output = Result<bool, PhotoDeliveryCanceled>> + Send,
    {
        let cache_key = PhotoFileIdCache::cache_key(bot_token, request.image_bytes);
        let cached_id = self.photo_cache.get(&cache_key);

        let mut result = self
            .send_photo_core(
                bot_token,
                request,
                cached_id.as_deref(),
                lane,
                cancel.clone(),
                can_send,
            )
            .await?;

        if let Some(ref file_id) = cached_id {
            if PhotoFileIdCache::is_invalid_photo_file_id(&result) {
                self.photo_cache.remove_if_matches(&cache_key, file_id);
                if let Some(guard) = can_send {
                    if cancel.is_cancelled() {
                        return Ok(publication_superseded_result());
                    }
                    match guard(cancel.clone()).await {
                        Ok(true) => {}
                        Ok(false) | Err(PhotoDeliveryCanceled) => {
                            return Ok(publication_superseded_result());
                        }
                    }
                }
                result = self
                    .send_photo_core(bot_token, request, None, lane, cancel, can_send)
                    .await?;
            }
        }

        if result.success && result.message_id.is_some_and(|id| id > 0) {
            self.photo_cache
                .cache_from_response(&cache_key, result.response_body.as_deref());
        }
        Ok(result)
    }

    async fn send_photo_core<F, Fut>(
        &self,
        bot_token: &str,
        request: SendPhotoRequest<'_>,
        file_id: Option<&str>,
        lane: SendLane,
        cancel: CancellationToken,
        can_send: Option<&F>,
    ) -> Result<TelegramApiResult, PhotoDeliveryCanceled>
    where
        F: Fn(CancellationToken) -> Fut + Send + Sync,
        Fut: Future<Output = Result<bool, PhotoDeliveryCanceled>> + Send,
    {
        let disable_notif = request
            .disable_notification
            .unwrap_or_else(|| self.is_quiet(request.chat_id));
        let form = match build_send_photo_form(request, disable_notif, file_id, false) {
            Ok(f) => f,
            Err(err) => {
                return Ok(TelegramApiResult::failed(None, Some(err), None, false));
            }
        };

        let url = self.build_url(bot_token, "sendPhoto", None);
        let resp = match self
            .post_multipart_checked(
                bot_token,
                &url,
                Some(request.chat_id),
                form,
                lane,
                cancel.clone(),
                can_send,
            )
            .await
        {
            Ok(resp) => resp,
            Err(PostError::Canceled) => return Err(PhotoDeliveryCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramApiResult::failed(None, Some(msg), None, false));
            }
        };

        if resp.status.is_success() && is_telegram_ok(&resp.body) {
            return Ok(TelegramApiResult::ok(
                Some(resp.status.as_u16()),
                try_extract_message_id(&resp.body),
                Some(resp.body),
            ));
        }

        if is_html_parse_error(resp.status, &resp.body) && !request.caption.is_empty() {
            let plain_form = match build_send_photo_form(request, disable_notif, file_id, true) {
                Ok(f) => f,
                Err(err) => {
                    return Ok(TelegramApiResult::failed(None, Some(err), None, false));
                }
            };
            return match self
                .post_multipart_checked(
                    bot_token,
                    &url,
                    Some(request.chat_id),
                    plain_form,
                    lane,
                    cancel,
                    can_send,
                )
                .await
            {
                Ok(plain_resp)
                    if plain_resp.status.is_success() && is_telegram_ok(&plain_resp.body) =>
                {
                    Ok(TelegramApiResult::ok(
                        Some(plain_resp.status.as_u16()),
                        try_extract_message_id(&plain_resp.body),
                        Some(plain_resp.body),
                    ))
                }
                Ok(plain_resp) => {
                    let explicit = is_explicit_telegram_rejection(&plain_resp.body);
                    Ok(TelegramApiResult::failed(
                        Some(plain_resp.status.as_u16()),
                        Some(extract_telegram_description(&plain_resp.body)),
                        Some(plain_resp.body),
                        explicit,
                    ))
                }
                Err(PostError::Canceled) => Err(PhotoDeliveryCanceled),
                Err(PostError::Failed(msg)) => {
                    Ok(TelegramApiResult::failed(None, Some(msg), None, false))
                }
            };
        }

        let explicit = is_explicit_telegram_rejection(&resp.body);
        Ok(TelegramApiResult::failed(
            Some(resp.status.as_u16()),
            Some(extract_telegram_description(&resp.body)),
            Some(resp.body),
            explicit,
        ))
    }

    pub async fn edit_photo(
        &self,
        bot_token: &str,
        request: EditPhotoRequest<'_>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        self.edit_photo_checked(bot_token, request, lane, cancel, &|| true)
            .await
    }

    pub async fn edit_photo_checked(
        &self,
        bot_token: &str,
        request: EditPhotoRequest<'_>,
        lane: SendLane,
        cancel: CancellationToken,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let cache_key = PhotoFileIdCache::cache_key(bot_token, &request.image_bytes);
        let cached_id = self.photo_cache.get(&cache_key);

        let mut result = self
            .edit_photo_core(
                bot_token,
                &request,
                cached_id.as_deref(),
                lane,
                cancel.clone(),
                can_send,
            )
            .await?;

        if let Some(ref file_id) = cached_id {
            if PhotoFileIdCache::is_invalid_photo_file_id(&result) {
                self.photo_cache.remove_if_matches(&cache_key, file_id);
                result = self
                    .edit_photo_core(bot_token, &request, None, lane, cancel, can_send)
                    .await?;
            }
        }

        if result.success && result.message_id.is_some_and(|id| id > 0) {
            self.photo_cache
                .cache_from_response(&cache_key, result.response_body.as_deref());
        }
        Ok(result)
    }

    async fn edit_photo_core(
        &self,
        bot_token: &str,
        request: &EditPhotoRequest<'_>,
        file_id: Option<&str>,
        lane: SendLane,
        cancel: CancellationToken,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let guard = |_: CancellationToken| {
            std::future::ready(Ok::<bool, PhotoDeliveryCanceled>(can_send()))
        };
        let form = match build_edit_photo_form(
            request.chat_id,
            request.message_id,
            request.caption,
            request.file_name,
            if file_id.is_some() {
                None
            } else {
                Some(request.image_bytes.as_slice())
            },
            file_id,
            false,
        ) {
            Ok(f) => f,
            Err(err) => {
                return Ok(TelegramApiResult::failed(None, Some(err), None, false));
            }
        };

        let url = self.build_url(bot_token, "editMessageMedia", None);
        let resp = match self
            .post_multipart_checked(
                bot_token,
                &url,
                Some(request.chat_id),
                form,
                lane,
                cancel.clone(),
                Some(&guard),
            )
            .await
        {
            Ok(resp) => resp,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramApiResult::failed(None, Some(msg), None, false));
            }
        };

        if resp.status.is_success() && is_telegram_ok(&resp.body) {
            return Ok(TelegramApiResult::ok(
                Some(resp.status.as_u16()),
                try_extract_message_id(&resp.body),
                Some(resp.body),
            ));
        }

        if is_html_parse_error(resp.status, &resp.body) && !request.caption.is_empty() {
            let plain_form = match build_edit_photo_form(
                request.chat_id,
                request.message_id,
                request.caption,
                request.file_name,
                if file_id.is_some() {
                    None
                } else {
                    Some(request.image_bytes.as_slice())
                },
                file_id,
                true,
            ) {
                Ok(f) => f,
                Err(err) => {
                    return Ok(TelegramApiResult::failed(None, Some(err), None, false));
                }
            };
            return match self
                .post_multipart_checked(
                    bot_token,
                    &url,
                    Some(request.chat_id),
                    plain_form,
                    lane,
                    cancel,
                    Some(&guard),
                )
                .await
            {
                Ok(plain_resp)
                    if plain_resp.status.is_success() && is_telegram_ok(&plain_resp.body) =>
                {
                    Ok(TelegramApiResult::ok(
                        Some(plain_resp.status.as_u16()),
                        try_extract_message_id(&plain_resp.body),
                        Some(plain_resp.body),
                    ))
                }
                Ok(plain_resp) => Ok(TelegramApiResult::failed(
                    Some(plain_resp.status.as_u16()),
                    Some(extract_telegram_description(&plain_resp.body)),
                    Some(plain_resp.body),
                    false,
                )),
                Err(PostError::Canceled) => Err(TelegramCanceled),
                Err(PostError::Failed(msg)) => {
                    Ok(TelegramApiResult::failed(None, Some(msg), None, false))
                }
            };
        }

        Ok(TelegramApiResult::failed(
            Some(resp.status.as_u16()),
            Some(extract_telegram_description(&resp.body)),
            Some(resp.body),
            false,
        ))
    }

    /// Replaces only the caption of an already published photo.
    /// An empty/whitespace caption omits both `caption` and `parse_mode` so Telegram clears it.
    pub async fn edit_message_caption(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        caption: &str,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        self.edit_schedule_message(
            bot_token,
            ScheduleMessageEdit {
                chat_id,
                message_id,
                body: caption,
                as_text: false,
            },
            lane,
            cancel,
            &|| true,
        )
        .await
    }

    /// Recheck eligibility after rate limiting and before each retry or HTML fallback.
    pub async fn edit_schedule_message(
        &self,
        bot_token: &str,
        edit: ScheduleMessageEdit<'_>,
        lane: SendLane,
        cancel: CancellationToken,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let ScheduleMessageEdit {
            chat_id,
            message_id,
            body: caption,
            as_text,
        } = edit;
        if chat_id.trim().is_empty() {
            return Ok(TelegramApiResult::failed(
                None,
                Some("chatId is empty.".to_owned()),
                None,
                false,
            ));
        }
        if message_id <= 0 {
            return Ok(TelegramApiResult::failed(
                None,
                Some("messageId is invalid.".to_owned()),
                None,
                false,
            ));
        }

        let trimmed_chat = chat_id.trim();
        let payload = if as_text {
            json!({
                "chat_id": trimmed_chat, "message_id": message_id, "text": caption,
                "parse_mode": "HTML", "disable_web_page_preview": true
            })
        } else if caption.trim().is_empty() {
            json!({
                "chat_id": trimmed_chat,
                "message_id": message_id
            })
        } else {
            json!({
                "chat_id": trimmed_chat,
                "message_id": message_id,
                "caption": caption,
                "parse_mode": "HTML"
            })
        };
        let url = self.build_url(
            bot_token,
            if as_text {
                "editMessageText"
            } else {
                "editMessageCaption"
            },
            None,
        );
        self.send_json_message(
            bot_token,
            &url,
            Some(trimmed_chat),
            &payload,
            SendJsonOptions {
                fixed_message_id: Some(message_id),
                can_send: Some(can_send),
                track_explicit_rejection: true,
                lane,
            },
            cancel,
        )
        .await
    }

    pub async fn get_me(
        &self,
        bot_token: &str,
        cancel: CancellationToken,
    ) -> Result<TelegramMeInfo, TelegramCanceled> {
        let url = self.build_url(bot_token, "getMe", None);
        let resp = match self.get_raw(&url, cancel).await {
            Ok(r) => r,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramMeInfo {
                    success: false,
                    bot_user_id: None,
                    error_text: Some(msg),
                    status_code: None,
                });
            }
        };

        if !resp.status.is_success() || !is_telegram_ok(&resp.body) {
            return Ok(TelegramMeInfo {
                success: false,
                bot_user_id: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(extract_telegram_description(&resp.body)),
            });
        }

        let id = serde_json::from_str::<Value>(&resp.body)
            .ok()
            .and_then(|v| v.get("result")?.get("id")?.as_i64());
        match id {
            Some(bot_user_id) => Ok(TelegramMeInfo {
                success: true,
                bot_user_id: Some(bot_user_id),
                error_text: None,
                status_code: Some(resp.status.as_u16()),
            }),
            None => Ok(TelegramMeInfo {
                success: false,
                bot_user_id: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some("Telegram getMe payload does not contain bot id.".to_owned()),
            }),
        }
    }

    pub async fn get_chat(
        &self,
        bot_token: &str,
        chat_id_or_username: &str,
        cancel: CancellationToken,
    ) -> Result<TelegramChatInfo, TelegramCanceled> {
        let query = format!("chat_id={}", encode_uri_component(chat_id_or_username));
        let url = self.build_url(bot_token, "getChat", Some(&query));
        let resp = match self.get_raw(&url, cancel).await {
            Ok(r) => r,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramChatInfo {
                    success: false,
                    chat_id: None,
                    chat_type: None,
                    title: None,
                    username: None,
                    is_forum: None,
                    error_text: Some(msg),
                    status_code: None,
                });
            }
        };

        if !resp.status.is_success() || !is_telegram_ok(&resp.body) {
            return Ok(TelegramChatInfo {
                success: false,
                chat_id: None,
                chat_type: None,
                title: None,
                username: None,
                is_forum: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(extract_telegram_description(&resp.body)),
            });
        }

        let doc = serde_json::from_str::<Value>(&resp.body).ok();
        let Some(result) = doc.as_ref().and_then(|v| v.get("result")) else {
            return Ok(TelegramChatInfo {
                success: false,
                chat_id: None,
                chat_type: None,
                title: None,
                username: None,
                is_forum: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some("Telegram getChat payload does not contain result.".to_owned()),
            });
        };

        let chat_id = extract_chat_id(result);
        let chat_type = extract_trimmed_string(result, "type");
        let title = extract_trimmed_string(result, "title");
        let username = extract_trimmed_string(result, "username");
        let is_forum = result.get("is_forum").and_then(Value::as_bool);
        let ok = chat_id.as_deref().is_some_and(|s| !s.trim().is_empty());

        Ok(TelegramChatInfo {
            success: ok,
            status_code: Some(resp.status.as_u16()),
            chat_id,
            chat_type,
            title,
            username,
            is_forum,
            error_text: if ok {
                None
            } else {
                Some("Unable to parse chat id.".to_owned())
            },
        })
    }

    pub async fn get_chat_member(
        &self,
        bot_token: &str,
        chat_id: &str,
        user_id: i64,
        cancel: CancellationToken,
    ) -> Result<TelegramChatMemberInfo, TelegramCanceled> {
        let query = format!(
            "chat_id={}&user_id={user_id}",
            encode_uri_component(chat_id)
        );
        let url = self.build_url(bot_token, "getChatMember", Some(&query));
        let resp = match self.get_raw(&url, cancel).await {
            Ok(r) => r,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramChatMemberInfo {
                    success: false,
                    status: None,
                    can_manage_topics: None,
                    can_pin_messages: None,
                    can_post_messages: None,
                    error_text: Some(msg),
                    status_code: None,
                });
            }
        };

        if !resp.status.is_success() || !is_telegram_ok(&resp.body) {
            return Ok(TelegramChatMemberInfo {
                success: false,
                status: None,
                can_manage_topics: None,
                can_pin_messages: None,
                can_post_messages: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(extract_telegram_description(&resp.body)),
            });
        }

        let doc = serde_json::from_str::<Value>(&resp.body).ok();
        let Some(result) = doc.as_ref().and_then(|v| v.get("result")) else {
            return Ok(TelegramChatMemberInfo {
                success: false,
                status: None,
                can_manage_topics: None,
                can_pin_messages: None,
                can_post_messages: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(
                    "Telegram getChatMember payload does not contain result.".to_owned(),
                ),
            });
        };

        let status = extract_trimmed_string(result, "status");
        let can_manage_topics = result.get("can_manage_topics").and_then(Value::as_bool);
        let can_pin_messages = result.get("can_pin_messages").and_then(Value::as_bool);
        let can_post_messages = result.get("can_post_messages").and_then(Value::as_bool);
        let ok = status.as_deref().is_some_and(|s| !s.is_empty());
        Ok(TelegramChatMemberInfo {
            success: ok,
            status,
            can_manage_topics,
            can_pin_messages,
            can_post_messages,
            status_code: Some(resp.status.as_u16()),
            error_text: if ok {
                None
            } else {
                Some("Unable to parse chat member status.".to_owned())
            },
        })
    }

    pub async fn create_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        name: &str,
        icon_color: Option<i32>,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramForumTopicInfo, TelegramCanceled> {
        let trimmed_chat = chat_id.trim();
        let trimmed_name = name.trim();
        if trimmed_chat.is_empty() || trimmed_name.is_empty() {
            return Ok(TelegramForumTopicInfo {
                success: false,
                message_thread_id: None,
                name: None,
                error_text: Some("chat_id and topic name are required.".to_owned()),
                status_code: None,
            });
        }
        let mut payload = json!({
            "chat_id": trimmed_chat,
            "name": trimmed_name,
        });
        if let Some(color) = icon_color {
            payload["icon_color"] = json!(color);
        }
        let url = self.build_url(bot_token, "createForumTopic", None);
        let resp = match self
            .post_json(
                bot_token,
                &url,
                Some(trimmed_chat),
                &payload,
                SendJsonOptions::new(lane),
                cancel,
            )
            .await
        {
            Ok(r) => r,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramForumTopicInfo {
                    success: false,
                    message_thread_id: None,
                    name: None,
                    error_text: Some(msg),
                    status_code: None,
                });
            }
        };

        if !resp.status.is_success() || !is_telegram_ok(&resp.body) {
            return Ok(TelegramForumTopicInfo {
                success: false,
                message_thread_id: None,
                name: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(extract_telegram_description(&resp.body)),
            });
        }

        let doc = serde_json::from_str::<Value>(&resp.body).ok();
        let result = doc.as_ref().and_then(|v| v.get("result"));
        let thread_id = result
            .and_then(|r| r.get("message_thread_id"))
            .and_then(Value::as_i64)
            .and_then(|id| i32::try_from(id).ok());
        let topic_name = result.and_then(|r| extract_trimmed_string(r, "name"));
        match thread_id {
            Some(id) if id > 0 => Ok(TelegramForumTopicInfo {
                success: true,
                message_thread_id: Some(id),
                name: topic_name.or_else(|| Some(trimmed_name.to_owned())),
                error_text: None,
                status_code: Some(resp.status.as_u16()),
            }),
            _ => Ok(TelegramForumTopicInfo {
                success: false,
                message_thread_id: None,
                name: topic_name,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(
                    "Telegram createForumTopic payload does not contain message_thread_id."
                        .to_owned(),
                ),
            }),
        }
    }

    pub async fn close_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let trimmed_chat = chat_id.trim();
        let payload = json!({
            "chat_id": trimmed_chat,
            "message_thread_id": message_thread_id,
        });
        let url = self.build_url(bot_token, "closeForumTopic", None);
        self.send_json_no_message_id(bot_token, &url, Some(trimmed_chat), &payload, lane, cancel)
            .await
    }

    pub async fn reopen_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let trimmed_chat = chat_id.trim();
        let payload = json!({
            "chat_id": trimmed_chat,
            "message_thread_id": message_thread_id,
        });
        let url = self.build_url(bot_token, "reopenForumTopic", None);
        self.send_json_no_message_id(bot_token, &url, Some(trimmed_chat), &payload, lane, cancel)
            .await
    }

    pub async fn close_general_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let trimmed_chat = chat_id.trim();
        let payload = json!({
            "chat_id": trimmed_chat,
        });
        let url = self.build_url(bot_token, "closeGeneralForumTopic", None);
        self.send_json_no_message_id(bot_token, &url, Some(trimmed_chat), &payload, lane, cancel)
            .await
    }

    pub async fn hide_general_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let trimmed_chat = chat_id.trim();
        let payload = json!({
            "chat_id": trimmed_chat,
        });
        let url = self.build_url(bot_token, "hideGeneralForumTopic", None);
        self.send_json_no_message_id(bot_token, &url, Some(trimmed_chat), &payload, lane, cancel)
            .await
    }

    pub async fn pin_chat_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        disable_notification: bool,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let trimmed_chat = chat_id.trim();
        let payload = json!({
            "chat_id": trimmed_chat,
            "message_id": message_id,
            "disable_notification": disable_notification,
        });
        let url = self.build_url(bot_token, "pinChatMessage", None);
        self.send_json_no_message_id(bot_token, &url, Some(trimmed_chat), &payload, lane, cancel)
            .await
    }

    pub async fn get_chat_member_count(
        &self,
        bot_token: &str,
        chat_id: &str,
        cancel: CancellationToken,
    ) -> Result<TelegramChatMemberCountInfo, TelegramCanceled> {
        let query = format!("chat_id={}", encode_uri_component(chat_id));
        let url = self.build_url(bot_token, "getChatMemberCount", Some(&query));
        let resp = match self.get_raw(&url, cancel).await {
            Ok(r) => r,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramChatMemberCountInfo {
                    success: false,
                    member_count: None,
                    error_text: Some(msg),
                    status_code: None,
                });
            }
        };

        if !resp.status.is_success() || !is_telegram_ok(&resp.body) {
            return Ok(TelegramChatMemberCountInfo {
                success: false,
                member_count: None,
                status_code: Some(resp.status.as_u16()),
                error_text: Some(extract_telegram_description(&resp.body)),
            });
        }

        let doc = serde_json::from_str::<Value>(&resp.body).ok();
        let count = doc
            .as_ref()
            .and_then(|v| v.get("result"))
            .and_then(extract_i64_flexible);
        match count {
            Some(c) => Ok(TelegramChatMemberCountInfo {
                success: true,
                status_code: Some(resp.status.as_u16()),
                member_count: Some(c.max(0)),
                error_text: None,
            }),
            None => Ok(TelegramChatMemberCountInfo {
                success: false,
                status_code: Some(resp.status.as_u16()),
                member_count: None,
                error_text: Some(
                    "Telegram getChatMemberCount payload does not contain member count.".to_owned(),
                ),
            }),
        }
    }

    async fn send_json_message(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        payload: &Value,
        options: SendJsonOptions<'_>,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        let resp = match self
            .post_json(bot_token, url, chat, payload, options, cancel.clone())
            .await
        {
            Ok(resp) => resp,
            Err(PostError::Canceled) => return Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                return Ok(TelegramApiResult::failed(None, Some(msg), None, false));
            }
        };

        if resp.status.is_success() && is_telegram_ok(&resp.body) {
            let msg_id = options
                .fixed_message_id
                .or_else(|| try_extract_message_id(&resp.body));
            return Ok(TelegramApiResult::ok(
                Some(resp.status.as_u16()),
                msg_id,
                Some(resp.body),
            ));
        }

        if is_html_parse_error(resp.status, &resp.body) {
            if let Some(plain_payload) = build_plain_text_json_fallback(payload) {
                return match self
                    .post_json(bot_token, url, chat, &plain_payload, options, cancel)
                    .await
                {
                    Ok(plain_resp)
                        if plain_resp.status.is_success() && is_telegram_ok(&plain_resp.body) =>
                    {
                        let msg_id = options
                            .fixed_message_id
                            .or_else(|| try_extract_message_id(&plain_resp.body));
                        Ok(TelegramApiResult::ok(
                            Some(plain_resp.status.as_u16()),
                            msg_id,
                            Some(plain_resp.body),
                        ))
                    }
                    Ok(plain_resp) => {
                        let explicit = options.track_explicit_rejection
                            && is_explicit_telegram_rejection(&plain_resp.body);
                        Ok(TelegramApiResult::failed(
                            Some(plain_resp.status.as_u16()),
                            Some(extract_telegram_description(&plain_resp.body)),
                            Some(plain_resp.body),
                            explicit,
                        ))
                    }
                    Err(PostError::Canceled) => Err(TelegramCanceled),
                    Err(PostError::Failed(msg)) => {
                        Ok(TelegramApiResult::failed(None, Some(msg), None, false))
                    }
                };
            }
        }

        let explicit =
            options.track_explicit_rejection && is_explicit_telegram_rejection(&resp.body);
        Ok(TelegramApiResult::failed(
            Some(resp.status.as_u16()),
            Some(extract_telegram_description(&resp.body)),
            Some(resp.body),
            explicit,
        ))
    }

    async fn send_json_no_message_id(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        payload: &Value,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        match self
            .post_json(
                bot_token,
                url,
                chat,
                payload,
                SendJsonOptions::new(lane),
                cancel,
            )
            .await
        {
            Ok(resp) if resp.status.is_success() && is_telegram_ok(&resp.body) => Ok(
                TelegramApiResult::ok(Some(resp.status.as_u16()), None, Some(resp.body)),
            ),
            Ok(resp) => Ok(TelegramApiResult::failed(
                Some(resp.status.as_u16()),
                Some(extract_telegram_description(&resp.body)),
                Some(resp.body),
                false,
            )),
            Err(PostError::Canceled) => Err(TelegramCanceled),
            Err(PostError::Failed(msg)) => {
                Ok(TelegramApiResult::failed(None, Some(msg), None, false))
            }
        }
    }

    async fn post_form(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        form: &[(String, String)],
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramHttpResponse, PostError> {
        self.post_form_checked(bot_token, url, chat, form, lane, cancel, None)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Same parameters as post_form plus a guard"
    )]
    async fn post_form_checked(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        form: &[(String, String)],
        lane: SendLane,
        cancel: CancellationToken,
        can_send: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<TelegramHttpResponse, PostError> {
        // Blocked private recipient is answered locally without waiting for a gate slot.
        if let Some(chat_id) = TelegramRecipientBlockRegistry::parse_private_chat(chat) {
            if self.private_recipients.is_blocked(bot_token, chat_id) {
                return Ok(TelegramRecipientBlockRegistry::rejected_response());
            }
        }
        let bot_key = TelegramRecipientBlockRegistry::bot_key(bot_token);
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .finish();

        self.send_gate
            .send(&bot_key, chat, lane, true, cancel, |attempt_cancel| {
                let encoded = encoded.clone();
                async move {
                    if can_send.is_some_and(|f| !f()) {
                        return Ok(TelegramRecipientBlockRegistry::superseded_response());
                    }
                    let generation = self.private_recipients.capture_generation(bot_token, chat);
                    if let Some(chat_id) = TelegramRecipientBlockRegistry::parse_private_chat(chat)
                    {
                        if self.private_recipients.is_blocked(bot_token, chat_id) {
                            return Ok(TelegramRecipientBlockRegistry::rejected_response());
                        }
                    }

                    let started = self.audit_logger.log_request(
                        "POST",
                        url,
                        &http::HeaderMap::new(),
                        None,
                        || Some(crate::logging::PRIVATE_TELEGRAM_BODY),
                    );
                    let req = self
                        .http
                        .post(url)
                        .header(
                            reqwest::header::CONTENT_TYPE,
                            "application/x-www-form-urlencoded",
                        )
                        .body(encoded);
                    let resp = self
                        .execute_http(req, "POST", url, started, &attempt_cancel, None)
                        .await?;
                    Ok(self
                        .private_recipients
                        .process_response(bot_token, chat, generation, resp))
                }
            })
            .await
            .map_err(map_gate_error)
    }

    async fn post_json(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        payload: &Value,
        options: SendJsonOptions<'_>,
        cancel: CancellationToken,
    ) -> Result<TelegramHttpResponse, PostError> {
        if let Some(chat_id) = TelegramRecipientBlockRegistry::parse_private_chat(chat) {
            if self.private_recipients.is_blocked(bot_token, chat_id) {
                return Ok(TelegramRecipientBlockRegistry::rejected_response());
            }
        }
        let bot_key = TelegramRecipientBlockRegistry::bot_key(bot_token);
        let body_json =
            serde_json::to_string(payload).map_err(|err| PostError::Failed(err.to_string()))?;

        self.send_gate
            .send(
                &bot_key,
                chat,
                options.lane,
                true,
                cancel,
                |attempt_cancel| {
                    let body_json = body_json.clone();
                    async move {
                        if options.can_send.is_some_and(|check| !check()) {
                            return Ok(TelegramRecipientBlockRegistry::superseded_response());
                        }
                        let generation =
                            self.private_recipients.capture_generation(bot_token, chat);
                        if let Some(chat_id) =
                            TelegramRecipientBlockRegistry::parse_private_chat(chat)
                        {
                            if self.private_recipients.is_blocked(bot_token, chat_id) {
                                return Ok(TelegramRecipientBlockRegistry::rejected_response());
                            }
                        }

                        let started = self.audit_logger.log_request(
                            "POST",
                            url,
                            &http::HeaderMap::new(),
                            None,
                            || Some(crate::logging::PRIVATE_TELEGRAM_BODY),
                        );
                        let req = self
                            .http
                            .post(url)
                            .header(reqwest::header::CONTENT_TYPE, "application/json")
                            .body(body_json);
                        let resp = self
                            .execute_http(req, "POST", url, started, &attempt_cancel, None)
                            .await?;
                        Ok(self
                            .private_recipients
                            .process_response(bot_token, chat, generation, resp))
                    }
                },
            )
            .await
            .map_err(map_gate_error)
    }

    async fn post_multipart(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        form: Form,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<TelegramHttpResponse, PostError> {
        self.post_multipart_checked(bot_token, url, chat, form, lane, cancel,
            None::<&fn(CancellationToken) -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>>).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Same parameters as post_multipart plus a guard"
    )]
    async fn post_multipart_checked<F, Fut>(
        &self,
        bot_token: &str,
        url: &str,
        chat: Option<&str>,
        form: Form,
        lane: SendLane,
        cancel: CancellationToken,
        can_send: Option<&F>,
    ) -> Result<TelegramHttpResponse, PostError>
    where
        F: Fn(CancellationToken) -> Fut + Send + Sync,
        Fut: Future<Output = Result<bool, PhotoDeliveryCanceled>> + Send,
    {
        if let Some(chat_id) = TelegramRecipientBlockRegistry::parse_private_chat(chat) {
            if self.private_recipients.is_blocked(bot_token, chat_id) {
                return Ok(TelegramRecipientBlockRegistry::rejected_response());
            }
        }
        let bot_key = TelegramRecipientBlockRegistry::bot_key(bot_token);
        let mut form_slot = Some(form);

        // Multipart uploads are non-replayable (`replayable = false`).
        self.send_gate
            .send(&bot_key, chat, lane, false, cancel, |attempt_cancel| {
                let form_opt = form_slot.take();
                async move {
                    if let Some(guard) = can_send {
                        if !matches!(guard(attempt_cancel.clone()).await, Ok(true)) {
                            return Ok(TelegramRecipientBlockRegistry::superseded_response());
                        }
                    }
                    let generation = self.private_recipients.capture_generation(bot_token, chat);
                    if let Some(chat_id) = TelegramRecipientBlockRegistry::parse_private_chat(chat)
                    {
                        if self.private_recipients.is_blocked(bot_token, chat_id) {
                            return Ok(TelegramRecipientBlockRegistry::rejected_response());
                        }
                    }
                    let Some(multipart) = form_opt else {
                        return Err(PostError::Failed(
                            "Multipart body cannot be replayed.".to_owned(),
                        ));
                    };

                    let started = self.audit_logger.log_request(
                        "POST",
                        url,
                        &http::HeaderMap::new(),
                        None,
                        || None,
                    );
                    let req = self.http.post(url).multipart(multipart);
                    let resp = self
                        .execute_http(req, "POST", url, started, &attempt_cancel, None)
                        .await?;
                    Ok(self
                        .private_recipients
                        .process_response(bot_token, chat, generation, resp))
                }
            })
            .await
            .map_err(map_gate_error)
    }

    async fn get_raw(
        &self,
        url: &str,
        cancel: CancellationToken,
    ) -> Result<TelegramHttpResponse, PostError> {
        let started =
            self.audit_logger
                .log_request("GET", url, &http::HeaderMap::new(), None, || None);
        let deadline = tokio::time::Instant::now() + self.metadata_timeout;
        self.execute_http(
            self.http.get(url),
            "GET",
            url,
            started,
            &cancel,
            Some(deadline),
        )
        .await
    }

    async fn execute_http(
        &self,
        request: reqwest::RequestBuilder,
        method: &str,
        url: &str,
        started: std::time::Instant,
        cancel: &CancellationToken,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<TelegramHttpResponse, PostError> {
        if cancel.is_cancelled() {
            self.audit_logger.log_canceled(method, url, started);
            return Err(PostError::Canceled);
        }

        let send_res = match deadline {
            Some(dl) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        self.audit_logger.log_canceled(method, url, started);
                        return Err(PostError::Canceled);
                    }
                    _ = tokio::time::sleep_until(dl) => {
                        self.audit_logger.log_failure(method, url, started, "TimeoutError");
                        return Err(PostError::Failed("Telegram did not answer in time.".to_owned()));
                    }
                    res = request.send() => res,
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        self.audit_logger.log_canceled(method, url, started);
                        return Err(PostError::Canceled);
                    }
                    res = request.send() => res,
                }
            }
        };

        let response = match send_res {
            Ok(resp) => resp,
            Err(err) => {
                if cancel.is_cancelled() {
                    self.audit_logger.log_canceled(method, url, started);
                    return Err(PostError::Canceled);
                }
                self.audit_logger
                    .log_failure(method, url, started, "HttpRequestError");
                let safe_msg = err.without_url().to_string();
                return Err(PostError::Failed(RequestResponseAuditLogger::sanitize_uri(
                    Some(&safe_msg),
                )));
            }
        };

        let status = response.status();
        let headers = response.headers().clone();
        let bytes = match read_bounded_body(
            response,
            DEFAULT_TELEGRAM_MAX_RESPONSE_BYTES,
            cancel,
            deadline,
        )
        .await
        {
            Ok(b) => b,
            Err(BoundedReadError::Canceled) => {
                self.audit_logger.log_canceled(method, url, started);
                return Err(PostError::Canceled);
            }
            Err(BoundedReadError::Timeout) => {
                self.audit_logger
                    .log_failure(method, url, started, "TimeoutError");
                return Err(PostError::Failed(
                    "Telegram did not answer in time.".to_owned(),
                ));
            }
            Err(BoundedReadError::TooLarge) => {
                self.audit_logger
                    .log_failure(method, url, started, "ResponseTooLarge");
                return Err(PostError::Failed(
                    "Telegram response exceeded size cap.".to_owned(),
                ));
            }
            Err(BoundedReadError::Transport) => {
                self.audit_logger
                    .log_failure(method, url, started, "TransportError");
                return Err(PostError::Failed("Telegram transport failed.".to_owned()));
            }
        };

        let body = String::from_utf8_lossy(&bytes).into_owned();
        self.audit_logger.log_response(
            AuditResponseMeta {
                method,
                uri: url,
                status_code: status.as_u16(),
                started,
            },
            &headers,
            None,
            || Some(crate::logging::PRIVATE_TELEGRAM_BODY),
        );

        Ok(TelegramHttpResponse::with_headers(status, headers, body))
    }
}

/// Lightweight borrowed handle binding all outgoing sends to a specific [`SendLane`].
#[derive(Debug, Clone, Copy)]
pub struct TelegramLaneClient<'a> {
    client: &'a TelegramApiClient,
    lane: SendLane,
}

impl<'a> TelegramLaneClient<'a> {
    pub fn lane(&self) -> SendLane {
        self.lane
    }

    pub async fn send_text_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        text: &str,
        options: SendTextOptions,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        self.client
            .send_text_message(bot_token, chat_id, text, options, self.lane, cancel)
            .await
    }

    pub async fn send_photo(
        &self,
        bot_token: &str,
        request: SendPhotoRequest<'_>,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        self.client
            .send_photo(bot_token, request, self.lane, cancel)
            .await
    }

    pub async fn edit_message_caption(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        caption: &str,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, TelegramCanceled> {
        self.client
            .edit_message_caption(bot_token, chat_id, message_id, caption, self.lane, cancel)
            .await
    }
}

enum PostError {
    Canceled,
    Failed(String),
}

fn map_gate_error(err: SendGateError<PostError>) -> PostError {
    match err {
        SendGateError::Canceled => PostError::Canceled,
        SendGateError::Timeout => PostError::Failed("Telegram did not answer in time.".to_owned()),
        SendGateError::Transport(inner) => inner,
    }
}

/// True when Telegram returned HTTP 429 or JSON `error_code: 429`.
pub fn is_rate_limited(result: &TelegramApiResult) -> bool {
    if result.status_code == Some(429) {
        return true;
    }
    let Some(body) = result.response_body.as_deref() else {
        return false;
    };
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.as_object()?.get("error_code")?.as_i64())
        == Some(429)
}

/// Extracts `parameters.retry_after` from a `TelegramApiResult`'s response body, if present.
pub fn read_result_retry_after(result: &TelegramApiResult) -> Option<Duration> {
    let body = result.response_body.as_deref()?;
    let doc = serde_json::from_str::<Value>(body).ok()?;
    read_retry_after_parts(Some(&doc), None)
}

/// Converts Telegram-subset HTML into plain text for fallback delivery on HTML parse errors.
/// Preserves `<a href="url">text</a>` as `text (url)`, strips supported Telegram HTML tags,
/// and decodes HTML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, numeric entities).
pub fn html_to_plain_text(html: &str) -> String {
    let with_links = match HTML_ANCHOR_RE.as_ref() {
        Some(re) => re.replace_all(html, "$2 ($1)").into_owned(),
        None => html.to_owned(),
    };
    let stripped = match HTML_TELEGRAM_TAGS_RE.as_ref() {
        Some(re) => re.replace_all(&with_links, "").into_owned(),
        None => with_links,
    };
    decode_html_entities(&stripped)
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        if let Some(prefix) = rest.get(..amp_idx) {
            out.push_str(prefix);
        }
        let after_amp = rest.get(amp_idx + 1..).unwrap_or("");
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = after_amp.get(..semi_idx).unwrap_or("");
            if semi_idx <= 12 {
                if let Some(decoded) = decode_single_entity(entity) {
                    out.push(decoded);
                    rest = after_amp.get(semi_idx + 1..).unwrap_or("");
                    continue;
                }
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{00a0}'),
        _ => {
            let num = entity.strip_prefix('#')?;
            let code =
                if let Some(hex_digits) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                    u32::from_str_radix(hex_digits, 16).ok()?
                } else {
                    num.parse::<u32>().ok()?
                };
            char::from_u32(code)
        }
    }
}

fn build_inline_keyboard(rows: &[Vec<InlineKeyboardButton>]) -> Option<Vec<Vec<Value>>> {
    if rows.is_empty() {
        return None;
    }
    let mut prepared_rows = Vec::new();
    for row in rows {
        let mut prepared_buttons = Vec::new();
        for button in row {
            let text = button.label.trim();
            let val = button.value.trim();
            if text.is_empty() || val.is_empty() {
                continue;
            }
            if let Some(raw_link) = val.strip_prefix("url:") {
                let candidate = raw_link.trim();
                if let Ok(parsed) = Url::parse(candidate) {
                    if parsed.scheme() == "https" {
                        prepared_buttons.push(json!({
                            "text": text,
                            "url": parsed.as_str()
                        }));
                        continue;
                    }
                }
            }
            if let Some(raw_webapp) = val.strip_prefix("webapp:") {
                let webapp_url = raw_webapp.trim();
                if !webapp_url.is_empty() {
                    prepared_buttons.push(json!({
                        "text": text,
                        "web_app": { "url": webapp_url }
                    }));
                    continue;
                }
            }
            prepared_buttons.push(json!({
                "text": text,
                "callback_data": val
            }));
        }
        if !prepared_buttons.is_empty() {
            prepared_rows.push(prepared_buttons);
        }
    }
    if prepared_rows.is_empty() {
        None
    } else {
        Some(prepared_rows)
    }
}

fn is_html_parse_error(status: StatusCode, body: &str) -> bool {
    status == StatusCode::BAD_REQUEST
        && extract_telegram_description(body)
            .to_ascii_lowercase()
            .contains("can't parse entities")
}

fn build_plain_text_json_fallback(payload: &Value) -> Option<Value> {
    let obj = payload.as_object()?;
    if obj.get("parse_mode").and_then(Value::as_str) != Some("HTML") {
        return None;
    }
    let mut plain = obj.clone();
    plain.remove("parse_mode");
    let mut converted = false;
    for field in ["text", "caption"] {
        if let Some(raw) = plain
            .get(field)
            .and_then(Value::as_str)
            .map(html_to_plain_text)
        {
            plain.insert(field.to_owned(), Value::String(raw));
            converted = true;
        }
    }
    converted.then_some(Value::Object(plain))
}

// A previous schedule is only context. Let Telegram deliver the update in
// the same chat/topic if that post disappeared, without a second send.
fn optional_reply_parameters(message_id: Option<i32>) -> Option<String> {
    let id = message_id.filter(|&id| id > 0)?;
    Some(json!({"message_id": id, "allow_sending_without_reply": true}).to_string())
}

fn build_send_photo_form(
    request: SendPhotoRequest<'_>,
    disable_notif: bool,
    file_id: Option<&str>,
    plain_fallback: bool,
) -> Result<Form, String> {
    let caption = if plain_fallback {
        html_to_plain_text(request.caption)
    } else {
        request.caption.to_owned()
    };
    let mut form = Form::new()
        .text("chat_id", request.chat_id.to_owned())
        .text("caption", caption);
    if !plain_fallback {
        form = form.text("parse_mode", "HTML".to_owned());
    }
    form = form.text(
        "disable_notification",
        if disable_notif { "true" } else { "false" }.to_owned(),
    );
    if let Some(reply) = optional_reply_parameters(request.reply_to_message_id) {
        form = form.text("reply_parameters", reply);
    }
    if let Some(thread_id) = request.message_thread_id.filter(|&id| id > 0) {
        form = form.text("message_thread_id", thread_id.to_string());
    }
    match file_id {
        Some(id) => {
            form = form.text("photo", id.to_owned());
        }
        None => {
            let part = Part::bytes(request.image_bytes.to_vec())
                .file_name(request.file_name.to_owned())
                .mime_str("image/png")
                .map_err(|err| err.to_string())?;
            form = form.part("photo", part);
        }
    }
    Ok(form)
}

fn build_edit_photo_form(
    chat_id: &str,
    message_id: i32,
    caption: &str,
    file_name: &str,
    image_bytes: Option<&[u8]>,
    file_id: Option<&str>,
    plain_fallback: bool,
) -> Result<Form, String> {
    let media_ref = file_id.unwrap_or("attach://photo");
    let media = if plain_fallback {
        json!({
            "type": "photo",
            "media": media_ref,
            "caption": html_to_plain_text(caption)
        })
        .to_string()
    } else {
        json!({
            "type": "photo",
            "media": media_ref,
            "caption": caption,
            "parse_mode": "HTML"
        })
        .to_string()
    };
    let media_part = Part::text(media)
        .mime_str("application/json")
        .map_err(|err| err.to_string())?;
    let mut form = Form::new()
        .text("chat_id", chat_id.to_owned())
        .text("message_id", message_id.to_string())
        .part("media", media_part);
    if file_id.is_none() {
        let bytes = image_bytes.unwrap_or_default().to_vec();
        let photo_part = Part::bytes(bytes)
            .file_name(file_name.to_owned())
            .mime_str("image/png")
            .map_err(|err| err.to_string())?;
        form = form.part("photo", photo_part);
    }
    Ok(form)
}

fn is_telegram_ok(body: &str) -> bool {
    if body.trim().is_empty() {
        return false;
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("ok")?.as_bool())
        == Some(true)
}

fn is_explicit_telegram_rejection(body: &str) -> bool {
    if body.trim().is_empty() {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    obj.get("ok").and_then(Value::as_bool) == Some(false)
        && obj
            .get("error_code")
            .and_then(Value::as_i64)
            .is_some_and(|code| (400..500).contains(&code))
}

fn extract_telegram_description(body: &str) -> String {
    if body.trim().is_empty() {
        return "Telegram API call failed.".to_owned();
    }
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(desc) = val.get("description").and_then(Value::as_str) {
            return desc.to_owned();
        }
    }
    trim_for_log(body, 400)
}

fn try_extract_message_id(body: &str) -> Option<i32> {
    let val = serde_json::from_str::<Value>(body).ok()?;
    let id = val
        .get("result")?
        .as_object()?
        .get("message_id")?
        .as_i64()?;
    i32::try_from(id).ok()
}

fn extract_chat_id(chat: &Value) -> Option<String> {
    let node = chat.get("id")?;
    if let Some(id) = node.as_i64() {
        return Some(id.to_string());
    }
    node.as_str().map(|s| s.trim().to_owned())
}

fn extract_trimmed_string(obj: &Value, field: &str) -> Option<String> {
    obj.get(field)?.as_str().map(|s| s.trim().to_owned())
}

fn extract_i64_flexible(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return Some(n);
    }
    value.as_str()?.trim().parse::<i64>().ok()
}

fn trim_for_log(value: &str, max_chars: usize) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(c) => out.push(c),
            None => return trimmed.to_owned(),
        }
    }
    if chars.next().is_some() {
        out.push_str("...");
        out
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn command_menu_has_one_entry_per_public_action() {
        let payload = TelegramApiClient::command_menu();
        let commands = payload["commands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["command"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            ["start", "schedule", "add", "ask", "settings", "help", "cancel"]
        );
        assert_eq!(payload["commands"][2]["description"], "Додати графік");
        assert_eq!(payload["commands"][4]["description"], "Ще");
    }

    #[test]
    fn html_to_plain_text_strips_tags_decodes_entities_and_keeps_links() {
        assert_eq!(
            html_to_plain_text("<b>🏠 Чат <Дім> &amp; Ко</b>"),
            "🏠 Чат <Дім> & Ко"
        );
        assert_eq!(
            html_to_plain_text(r#"<a href="https://x.ua/p">Сайт</a> <bad"#),
            "Сайт (https://x.ua/p) <bad"
        );
    }

    #[test]
    fn rate_limit_helpers_read_error_code_and_retry_after() {
        let limited = TelegramApiResult::failed(
            Some(400),
            Some("Too Many Requests".to_owned()),
            Some(r#"{"ok":false,"error_code":429,"parameters":{"retry_after":12}}"#.to_owned()),
            true,
        );
        let plain = TelegramApiResult::failed(
            Some(400),
            Some("Bad Request".to_owned()),
            Some(r#"{"ok":false,"error_code":400}"#.to_owned()),
            true,
        );
        assert!(is_rate_limited(&limited));
        assert_eq!(
            read_result_retry_after(&limited),
            Some(Duration::from_secs(12))
        );
        assert!(!is_rate_limited(&plain));
        assert_eq!(read_result_retry_after(&plain), None);
    }

    #[tokio::test]
    async fn voice_download_checks_telegram_identity_and_ogg_opus() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..Default::default()
        })?;
        Mock::given(method("POST"))
            .and(path("/bot1:test/getFile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"ok":true,"result":{"file_id":"a","file_path":"voice/file_1.oga"}}),
            ))
            .mount(&server)
            .await;
        let mut audio = vec![0; 36];
        audio[..4].copy_from_slice(b"OggS");
        audio[28..].copy_from_slice(b"OpusHead");
        Mock::given(method("GET"))
            .and(path("/file/bot1:test/voice/file_1.oga"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(audio.clone()))
            .expect(1)
            .mount(&server)
            .await;
        assert!(api.download_voice("1:test", "b").await.is_none());
        assert_eq!(api.download_voice("1:test", "a").await, Some(audio));
        Ok(())
    }

    #[tokio::test]
    async fn superseded_text_and_queued_photo_never_reach_http() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let server = MockServer::start().await;
        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..Default::default()
        })?;
        let text = api
            .send_text_checked(
                "1:token",
                "-1001",
                "stale",
                SendTextOptions::default(),
                SendLane::Background,
                CancellationToken::new(),
                Some(&|| false),
            )
            .await?;
        let checks = AtomicUsize::new(0);
        let photo = api
            .send_publication_photo(
                "1:token",
                SendPhotoRequest {
                    chat_id: "-1002",
                    image_bytes: b"image",
                    caption: "stale",
                    file_name: "test.png",
                    reply_to_message_id: None,
                    message_thread_id: None,
                    disable_notification: None,
                },
                SendLane::Background,
                |_| std::future::ready(Ok(checks.fetch_add(1, Ordering::SeqCst) == 0)),
                CancellationToken::new(),
            )
            .await?;
        assert!(checks.load(Ordering::SeqCst) >= 2);
        let edit = api
            .edit_photo_checked(
                "1:token",
                EditPhotoRequest {
                    chat_id: "-1003",
                    message_id: 9,
                    image_bytes: b"png".to_vec(),
                    caption: "stale",
                    file_name: "test.png",
                },
                SendLane::Background,
                CancellationToken::new(),
                &|| false,
            )
            .await?;
        for as_text in [true, false] {
            let result = api
                .edit_schedule_message(
                    "1:token",
                    ScheduleMessageEdit {
                        chat_id: "-1004",
                        message_id: 9,
                        body: "stale",
                        as_text,
                    },
                    SendLane::Background,
                    CancellationToken::new(),
                    &|| false,
                )
                .await?;
            assert_eq!(result.status_code, Some(409));
            assert_eq!(result.error_text.as_deref(), Some("publication_superseded"));
        }
        for result in [text, photo, edit] {
            assert_eq!(result.status_code, Some(409));
            assert_eq!(result.error_text.as_deref(), Some("publication_superseded"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_html_parse_error_falls_back_once_to_plain_text() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/bot1:token/sendMessage"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities: Unsupported start tag"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:token/sendMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true,"result":{"message_id":42}}"#),
            )
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let res = api
            .send_text_message(
                "1:token",
                "123",
                "<b>🏠 Чат <Дім> &amp; Ко</b>",
                SendTextOptions {
                    reply_to_message_id: Some(321),
                    message_thread_id: Some(7),
                    ..Default::default()
                },
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;

        assert!(res.success);
        assert_eq!(res.message_id, Some(42));
        let received = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        assert_eq!(received.len(), 2);
        let first_body = String::from_utf8_lossy(&received[0].body);
        let second_body = String::from_utf8_lossy(&received[1].body);
        for req in &received {
            let fields = url::form_urlencoded::parse(&req.body)
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(fields["message_thread_id"], "7");
            assert!(!fields.contains_key("reply_to_message_id"));
            assert_eq!(
                serde_json::from_str::<Value>(&fields["reply_parameters"])?,
                json!({"message_id": 321, "allow_sending_without_reply": true})
            );
        }
        assert!(first_body.contains("parse_mode=HTML"));
        assert!(!second_body.contains("parse_mode"));
        assert!(second_body.contains(
            &url::form_urlencoded::byte_serialize("🏠 Чат <Дім> & Ко".as_bytes())
                .collect::<String>()
        ));
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_photo_cache_reuses_file_id_and_evicts_on_invalid_file_id(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let ok_body = r#"{"ok":true,"result":{"message_id":77,"photo":[{"file_id":"small","width":90,"height":90},{"file_id":"large-id","width":800,"height":1200}]}}"#;

        // 1st upload succeeds and populates cache.
        Mock::given(method("POST"))
            .and(path("/bot1:token/sendPhoto"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ok_body))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // 2nd send uses cached file_id and gets explicit 400 wrong file identifier.
        Mock::given(method("POST"))
            .and(path("/bot1:token/sendPhoto"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"ok":false,"error_code":400,"description":"Bad Request: wrong file identifier"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // 3rd send re-uploads bytes and succeeds.
        Mock::given(method("POST"))
            .and(path("/bot1:token/sendPhoto"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ok_body))
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let first = api
            .send_photo(
                "1:token",
                SendPhotoRequest {
                    chat_id: "1",
                    image_bytes: &[137, 80, 78, 71],
                    caption: "cap1",
                    file_name: "day.png",
                    reply_to_message_id: None,
                    message_thread_id: None,
                    disable_notification: None,
                },
                SendLane::Background,
                CancellationToken::new(),
            )
            .await?;
        assert!(first.success);

        let second = api
            .send_photo(
                "1:token",
                SendPhotoRequest {
                    chat_id: "2",
                    image_bytes: &[137, 80, 78, 71],
                    caption: "cap2",
                    file_name: "day.png",
                    reply_to_message_id: Some(321),
                    message_thread_id: Some(7),
                    disable_notification: None,
                },
                SendLane::Background,
                CancellationToken::new(),
            )
            .await?;
        assert!(second.success);

        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        assert_eq!(requests.len(), 3);
        assert!(String::from_utf8_lossy(&requests[0].body).contains("day.png"));
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("reply_parameters"));
        for req in &requests[1..] {
            let body = String::from_utf8_lossy(&req.body);
            assert!(body.contains("name=\"message_thread_id\"\r\n\r\n7\r\n"));
            assert!(!body.contains("reply_to_message_id"));
            let reply = body
                .split_once("name=\"reply_parameters\"\r\n\r\n")
                .and_then(|(_, part)| part.lines().next())
                .ok_or_else(|| anyhow::anyhow!("missing photo reply parameters"))?;
            assert_eq!(
                serde_json::from_str::<Value>(reply)?,
                json!({"message_id": 321, "allow_sending_without_reply": true})
            );
        }
        let req1 = String::from_utf8_lossy(&requests[1].body);
        assert!(!req1.contains("day.png"));
        assert!(req1.contains("large-id"));
        assert!(String::from_utf8_lossy(&requests[2].body).contains("day.png"));
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_blocked_private_recipient_is_suppressed_until_cleared() -> anyhow::Result<()>
    {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/bot999:secret/sendMessage"))
            .respond_with(ResponseTemplate::new(403).set_body_string(
                r#"{"ok":false,"error_code":403,"description":"Forbidden: bot was blocked by the user"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot999:secret/sendMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true,"result":{"message_id":9}}"#),
            )
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let r1 = api
            .send_text_message(
                "999:secret",
                "123",
                "hi",
                SendTextOptions::default(),
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(r1.status_code, Some(403));
        assert!(api.is_private_recipient_blocked("999:secret", 123));

        // Second send is answered locally without hitting HTTP.
        let r2 = api
            .send_text_message(
                "999:secret",
                "123",
                "second",
                SendTextOptions::default(),
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(r2.status_code, Some(403));
        let reqs_after_r2 = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        assert_eq!(reqs_after_r2.len(), 1);

        // Clearing resumes delivery.
        api.clear_private_recipient_blocked("999:secret", 123);
        let r3 = api
            .send_text_message(
                "999:secret",
                "123",
                "back",
                SendTextOptions::default(),
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert!(r3.success);
        let reqs_after_r3 = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        assert_eq!(reqs_after_r3.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_poll_updates_bounds_retry_after_and_sorts_updates() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bot1:tok/getUpdates"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "120")
                    .set_body_string(r#"{"ok":false,"parameters":{"retry_after":2}}"#),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bot1:tok/getUpdates"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true,"result":[{"update_id":44},{"update_id":43}]}"#),
            )
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let rate_limited = api
            .poll_updates("1:tok", 42, 20, CancellationToken::new())
            .await?;
        assert!(!rate_limited.success);
        assert_eq!(rate_limited.retry_after, Some(Duration::from_secs(120)));

        let ok = api
            .poll_updates("1:tok", 42, 20, CancellationToken::new())
            .await?;
        assert!(ok.success);
        let ids: Vec<i64> = ok.updates.iter().map(|u| u.update_id).collect();
        assert_eq!(ids, vec![43, 44]);
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_edit_message_caption_omits_caption_when_blank() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/editMessageCaption"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true,"result":{"message_id":321}}"#),
            )
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let res = api
            .edit_message_caption(
                "1:tok",
                "-100123",
                321,
                "   ",
                SendLane::Background,
                CancellationToken::new(),
            )
            .await?;
        assert!(res.success);
        let reqs = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        let body: Value = serde_json::from_slice(&reqs[0].body)?;
        assert_eq!(body.get("chat_id").and_then(Value::as_str), Some("-100123"));
        assert_eq!(body.get("message_id").and_then(Value::as_i64), Some(321));
        assert!(body.get("caption").is_none());
        assert!(body.get("parse_mode").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_send_typing_action_isolates_redirect_oversize_and_403_block(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;

        // 1. Success
        Mock::given(method("POST"))
            .and(path("/bot1:secret-typing/sendChatAction"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":true}"#),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // 2. Oversize (> 4 KiB) rejected cleanly without leaking token
        let huge = format!(
            r#"{{"ok":true,"result":true,"pad":"{}"}}"#,
            "x".repeat(5000)
        );
        Mock::given(method("POST"))
            .and(path("/bot1:secret-typing/sendChatAction"))
            .respond_with(ResponseTemplate::new(200).set_body_string(huge))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // 3. 302 redirect rejected without following
        Mock::given(method("POST"))
            .and(path("/bot1:secret-typing/sendChatAction"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "https://attacker.invalid/steal"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // 4. 403 blocked user records suppression locally
        Mock::given(method("POST"))
            .and(path("/bot1:secret-typing/sendChatAction"))
            .respond_with(ResponseTemplate::new(403).set_body_string(
                r#"{"ok":false,"error_code":403,"description":"Forbidden: bot was blocked by the user"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let r1 = api
            .send_typing_action("1:secret-typing", 555, CancellationToken::new())
            .await?;
        assert!(r1.success);

        let r2 = api
            .send_typing_action("1:secret-typing", 555, CancellationToken::new())
            .await?;
        assert!(!r2.success);
        assert_eq!(r2.error_text.as_deref(), Some("typing_unavailable"));
        assert!(r2.response_body.is_none());

        let r3 = api
            .send_typing_action("1:secret-typing", 555, CancellationToken::new())
            .await?;
        assert!(!r3.success);
        assert_eq!(r3.status_code, Some(302));

        let r4 = api
            .send_typing_action("1:secret-typing", 555, CancellationToken::new())
            .await?;
        assert!(!r4.success);
        assert!(api.is_private_recipient_blocked("1:secret-typing", 555));

        // 5th call is locally suppressed (0 additional HTTP calls)
        let r5 = api
            .send_typing_action("1:secret-typing", 555, CancellationToken::new())
            .await?;
        assert_eq!(r5.status_code, Some(403));
        let reqs = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        assert_eq!(reqs.len(), 4);
        Ok(())
    }

    #[test]
    fn polling_backoff_doubles_to_60s_honors_longer_retry_after_and_resets() {
        use crate::telegram::types::TelegramPollingBackoff;

        let mut backoff = TelegramPollingBackoff::new();
        let fail = TelegramPollingResult::failed(Some(500), "http_error", None);
        let delays: Vec<u64> = (0..8).map(|_| backoff.get_delay(&fail).as_secs()).collect();
        assert_eq!(delays, vec![1, 2, 4, 8, 16, 32, 60, 60]);

        let limited =
            TelegramPollingResult::failed(Some(429), "http_error", Some(Duration::from_secs(90)));
        assert_eq!(backoff.get_delay(&limited), Duration::from_secs(90));

        let ok = TelegramPollingResult::ok(Vec::new(), 200);
        assert_eq!(backoff.get_delay(&ok), Duration::ZERO);
        assert_eq!(backoff.get_delay(&fail), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn wiremock_http_rejects_redirect_and_bounds_metadata_get_timeout() -> anyhow::Result<()>
    {
        let redirect_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bot99:secret-token/getMe"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "https://attacker.invalid/leak"),
            )
            .expect(1)
            .mount(&redirect_server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: redirect_server.uri(),
            ..TelegramApiClientConfig::default()
        })?;
        let redirected = api
            .get_me("99:secret-token", CancellationToken::new())
            .await?;
        assert!(!redirected.success);
        assert_eq!(redirected.status_code, Some(302));

        // Stalled metadata GET hits explicit metadata_timeout without hanging indefinitely.
        let slow_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bot99:secret-token/getMe"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(5))
                    .set_body_string(r#"{"ok":true,"result":{"id":1}}"#),
            )
            .mount(&slow_server)
            .await;

        let fast_timeout_api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: slow_server.uri(),
            metadata_timeout: Duration::from_millis(80),
            ..TelegramApiClientConfig::default()
        })?;
        let timed_out = fast_timeout_api
            .get_me("99:secret-token", CancellationToken::new())
            .await?;
        assert!(!timed_out.success);
        assert_eq!(
            timed_out.error_text.as_deref(),
            Some("Telegram did not answer in time.")
        );
        assert!(!timed_out
            .error_text
            .as_deref()
            .unwrap_or("")
            .contains("secret-token"));
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_json_and_photo_html_parse_errors_fallback_and_disable_notification_overrides(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/editMessageCaption"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/editMessageCaption"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true,"result":{"message_id":55}}"#),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/sendMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true,"result":{"message_id":56}}"#),
            )
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let edit_res = api
            .edit_message_caption(
                "1:tok",
                "123",
                55,
                "<b>Графік <Дім></b>",
                SendLane::Background,
                CancellationToken::new(),
            )
            .await?;
        assert!(edit_res.success);

        let text_res = api
            .send_text_message(
                "1:tok",
                "123",
                "quiet override",
                SendTextOptions {
                    disable_notification: Some(true),
                    ..SendTextOptions::default()
                },
                SendLane::Background,
                CancellationToken::new(),
            )
            .await?;
        assert!(text_res.success);

        let reqs = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing requests"))?;
        assert_eq!(reqs.len(), 3);
        let second_edit: Value = serde_json::from_slice(&reqs[1].body)?;
        assert!(second_edit.get("parse_mode").is_none());
        assert_eq!(
            second_edit.get("caption").and_then(Value::as_str),
            Some("Графік <Дім>")
        );
        let text_body = String::from_utf8_lossy(&reqs[2].body);
        assert!(text_body.contains("disable_notification=true"));
        Ok(())
    }

    #[tokio::test]
    async fn wiremock_forum_topic_creation_closing_pinning_and_permissions() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bot1:tok/getChat"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"ok":true,"result":{"id":-1001234567,"type":"supergroup","title":"Community","is_forum":true}}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bot1:tok/getChatMember"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"ok":true,"result":{"status":"administrator","can_manage_topics":true,"can_pin_messages":true,"can_post_messages":false}}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/createForumTopic"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"ok":true,"result":{"message_thread_id":42,"name":"📢 Оновлення"}}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/pinChatMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":true}"#))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/closeForumTopic"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":true}"#))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/closeGeneralForumTopic"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":true}"#))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/bot1:tok/hideGeneralForumTopic"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":true}"#))
            .mount(&server)
            .await;

        let api = TelegramApiClient::new(TelegramApiClientConfig {
            api_base_url: server.uri(),
            ..TelegramApiClientConfig::default()
        })?;

        let chat = api
            .get_chat("1:tok", "-1001234567", CancellationToken::new())
            .await?;
        assert!(chat.success);
        assert_eq!(chat.is_forum, Some(true));

        let member = api
            .get_chat_member("1:tok", "-1001234567", 99, CancellationToken::new())
            .await?;
        assert!(member.success);
        assert_eq!(member.can_manage_topics, Some(true));
        assert_eq!(member.can_pin_messages, Some(true));
        assert_eq!(member.can_post_messages, Some(false));

        let topic = api
            .create_forum_topic(
                "1:tok",
                "-1001234567",
                "📢 Оновлення",
                Some(0x6FB9F0),
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert!(topic.success);
        assert_eq!(topic.message_thread_id, Some(42));

        let pin = api
            .pin_chat_message(
                "1:tok",
                "-1001234567",
                100,
                true,
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert!(pin.success);

        let closed = api
            .close_forum_topic(
                "1:tok",
                "-1001234567",
                42,
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert!(closed.success);

        let general_closed = api
            .close_general_forum_topic(
                "1:tok",
                "-1001234567",
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert!(general_closed.success);

        let general_hidden = api
            .hide_general_forum_topic(
                "1:tok",
                "-1001234567",
                SendLane::Interactive,
                CancellationToken::new(),
            )
            .await?;
        assert!(general_hidden.success);
        Ok(())
    }
}
