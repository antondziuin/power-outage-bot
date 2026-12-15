//! Concrete network adapters implementing [`TelegramPort`], [`DataApiPort`], and
//! [`ScheduleCollectorPort`] over `dtek-net`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dtek_core::config::{DtekDataApiOptions, TelegramChannelOutageBotOptions};
use dtek_core::models::{
    DtekAddressLookupRequest, DtekDataApiBootstrapRequest, DtekDataApiBootstrapStatus,
    DtekDataApiBotMetadata, DtekDataApiBuildingsPage, DtekDataApiImportRequest,
    DtekDataApiImportResult, DtekDataApiRegionSchedule, DtekDataApiSettlementsPage,
    DtekDataApiStreetWatch, DtekDataApiStreetsPage, DtekDataApiSubscription,
    DtekDataApiSubscriptionCreate, DtekDataApiSubscriptionCreateResult,
    DtekDataApiSubscriptionUpdate, DtekDataApiSubscriptionsPage, DtekDataApiTelegramStatusResult,
    DtekDataApiUser, DtekDataApiUserProfile, DtekHouseCandidatesResult, DtekRegionSnapshot,
    DtekStreetCatalogResult, DtekValueCandidatesResult, TelegramApiResult, TelegramChatInfo,
    TelegramChatMemberCountInfo, TelegramChatMemberInfo, TelegramForumTopicInfo, TelegramMeInfo,
};
use dtek_net::{
    CatalogPage, CollectorError, CompositeScheduleCollector,
    DataApiChangeCursor as NetChangeCursor, DataApiClientError, DtekDataApiClient,
    DtekRequestCoordinator, EditInlineKeyboardRequest, EditPhotoRequest, HouseCandidatesQuery,
    InlineKeyboardButton, MykolaivClient, QuietChatPredicate, RegionSnapshotRequest,
    ReplyKeyboardMessage, ScheduleCollector, SendDocumentRequest, SendLane as NetSendLane,
    SendPhotoRequest as NetSendPhotoRequest, SendTextOptions, StreetCandidatesQuery,
    TelegramApiClient, TelegramApiClientConfig, TelegramCanceled,
};
use parking_lot::Mutex;

use crate::adapters::CancelOnDrop;
use crate::error::{BotLogicError, BotResult};
use crate::ports::{
    DataApiChangeCursor, DataApiChangeHint, DataApiChangePage, DataApiPort, InlineButton,
    ScheduleCollectorPort, SendLane, SendPhotoRequest, SendTextRequest, TelegramPollOutcome,
    TelegramPort,
};

fn map_lane(lane: SendLane) -> NetSendLane {
    match lane {
        SendLane::Interactive => NetSendLane::Interactive,
        SendLane::Background => NetSendLane::Background,
    }
}

fn map_button(btn: &InlineButton) -> InlineKeyboardButton {
    match btn {
        InlineButton::Callback { text, data } => InlineKeyboardButton::callback(text, data),
        InlineButton::WebApp { text, url } => InlineKeyboardButton::web_app(text, url),
        InlineButton::Url { text, url } => InlineKeyboardButton::url(text, url),
    }
}

fn map_button_rows(rows: &[Vec<InlineButton>]) -> Vec<Vec<InlineKeyboardButton>> {
    rows.iter()
        .map(|row| row.iter().map(map_button).collect())
        .collect()
}

fn map_tg_cancel(_: TelegramCanceled) -> BotLogicError {
    BotLogicError::Cancelled
}

type BlockedRecipientsQueue = Arc<Mutex<Vec<(i64, DateTime<Utc>)>>>;

/// Concrete [`TelegramPort`] backed by `dtek-net::TelegramApiClient` (direct connection, never proxied).
#[derive(Clone)]
pub struct TelegramClientAdapter {
    client: Arc<TelegramApiClient>,
    newly_blocked: BlockedRecipientsQueue,
}

impl std::fmt::Debug for TelegramClientAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramClientAdapter")
            .field("client", &self.client)
            .finish()
    }
}

impl TelegramClientAdapter {
    pub fn new(config: TelegramApiClientConfig) -> BotResult<Self> {
        let client = TelegramApiClient::new(config)
            .map_err(|err| BotLogicError::Telegram(err.to_string()))?;
        Ok(Self::from_client(Arc::new(client)))
    }

    pub fn from_client(client: Arc<TelegramApiClient>) -> Self {
        let newly_blocked: BlockedRecipientsQueue = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&newly_blocked);
        client.on_private_recipient_blocked(Arc::new(move |user_id| {
            sink.lock().push((user_id, Utc::now()));
        }));
        Self {
            client,
            newly_blocked,
        }
    }

    #[must_use]
    pub fn inner(&self) -> &TelegramApiClient {
        &self.client
    }

    /// Registers a quiet-hours predicate (typically `StateHandle::is_quiet_chat`) so outgoing
    /// Telegram posts set `disable_notification = true` during configured quiet hours.
    pub fn set_quiet_chat_predicate(&self, predicate: Option<QuietChatPredicate>) {
        self.client.set_quiet_chat_predicate(predicate);
    }
}

#[async_trait]
impl TelegramPort for TelegramClientAdapter {
    async fn download_voice(&self, bot_token: &str, file_id: &str) -> Option<Vec<u8>> {
        self.client.download_voice(bot_token, file_id).await
    }
    async fn poll_updates(
        &self,
        bot_token: &str,
        offset: i64,
        timeout_seconds: i32,
    ) -> BotResult<TelegramPollOutcome> {
        let cancel = CancelOnDrop::new();
        let res = self
            .client
            .poll_updates(bot_token, offset, timeout_seconds, cancel.token())
            .await
            .map_err(map_tg_cancel)?;
        Ok(TelegramPollOutcome {
            success: res.success,
            updates: res.updates,
            status_code: res.status_code,
            failure_code: res.failure_code,
            retry_after: res.retry_after,
        })
    }

    async fn set_my_commands(&self, bot_token: &str) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .set_my_commands(bot_token, NetSendLane::Background, cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn get_me(&self, bot_token: &str) -> BotResult<TelegramMeInfo> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_me(bot_token, cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn get_chat(&self, bot_token: &str, chat_id: &str) -> BotResult<TelegramChatInfo> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_chat(bot_token, chat_id, cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn get_chat_member(
        &self,
        bot_token: &str,
        chat_id: &str,
        user_id: i64,
    ) -> BotResult<TelegramChatMemberInfo> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_chat_member(bot_token, chat_id, user_id, cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn get_chat_member_count(
        &self,
        bot_token: &str,
        chat_id: &str,
    ) -> BotResult<TelegramChatMemberCountInfo> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_chat_member_count(bot_token, chat_id, cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_text(
        &self,
        bot_token: &str,
        request: SendTextRequest,
    ) -> BotResult<TelegramApiResult> {
        self.send_publication_text(bot_token, request, &|| true)
            .await
    }

    async fn send_publication_text(
        &self,
        bot_token: &str,
        request: SendTextRequest,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .send_text_checked(
                bot_token,
                &request.chat_id,
                &request.text,
                SendTextOptions {
                    remove_reply_keyboard: request.remove_reply_keyboard,
                    reply_to_message_id: request.reply_to_message_id,
                    message_thread_id: request.message_thread_id,
                    disable_notification: request.disable_notification.then_some(true),
                },
                map_lane(request.lane),
                cancel.token(),
                Some(can_send),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_reply_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        text: &str,
        buttons: &[String],
        one_time_keyboard: bool,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .send_reply_keyboard_message(
                bot_token,
                ReplyKeyboardMessage {
                    chat_id,
                    text,
                    buttons,
                    one_time_keyboard,
                },
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        text: &str,
        rows: &[Vec<InlineButton>],
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let mapped = map_button_rows(rows);
        let cancel = CancelOnDrop::new();
        self.client
            .send_inline_keyboard_message(
                bot_token,
                chat_id,
                text,
                &mapped,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn edit_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        message_id: i32,
        text: &str,
        rows: &[Vec<InlineButton>],
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let mapped = map_button_rows(rows);
        let cancel = CancelOnDrop::new();
        self.client
            .edit_inline_keyboard_message(
                bot_token,
                EditInlineKeyboardRequest {
                    chat_id,
                    message_id,
                    text,
                    rows: &mapped,
                },
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn remove_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        message_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let chat_str = chat_id.to_string();
        let cancel = CancelOnDrop::new();
        self.client
            .remove_inline_keyboard(
                bot_token,
                &chat_str,
                message_id,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_photo(
        &self,
        bot_token: &str,
        request: SendPhotoRequest,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .send_photo(
                bot_token,
                NetSendPhotoRequest {
                    chat_id: &request.chat_id,
                    image_bytes: &request.png_bytes,
                    caption: &request.caption,
                    file_name: &request.file_name,
                    reply_to_message_id: request.reply_to_message_id,
                    message_thread_id: request.message_thread_id,
                    disable_notification: request.disable_notification.then_some(true),
                },
                map_lane(request.lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_publication_photo(
        &self,
        bot_token: &str,
        request: SendPhotoRequest,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .send_publication_photo(
                bot_token,
                NetSendPhotoRequest {
                    chat_id: &request.chat_id,
                    image_bytes: &request.png_bytes,
                    caption: &request.caption,
                    file_name: &request.file_name,
                    reply_to_message_id: request.reply_to_message_id,
                    message_thread_id: request.message_thread_id,
                    disable_notification: request.disable_notification.then_some(true),
                },
                map_lane(request.lane),
                |_| std::future::ready(Ok(can_send())),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn edit_photo_media(
        &self,
        bot_token: &str,
        request: crate::ports::EditPhotoMediaRequest,
    ) -> BotResult<TelegramApiResult> {
        self.edit_publication_photo(bot_token, request, &|| true)
            .await
    }

    async fn edit_publication_photo(
        &self,
        bot_token: &str,
        request: crate::ports::EditPhotoMediaRequest,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .edit_photo_checked(
                bot_token,
                EditPhotoRequest {
                    chat_id: &request.chat_id,
                    message_id: request.message_id,
                    image_bytes: request.png_bytes,
                    caption: &request.caption,
                    file_name: &request.file_name,
                },
                map_lane(request.lane),
                cancel.token(),
                can_send,
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn edit_schedule_message(
        &self,
        bot_token: &str,
        edit: dtek_net::telegram::ScheduleMessageEdit<'_>,
        lane: SendLane,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .edit_schedule_message(bot_token, edit, map_lane(lane), cancel.token(), can_send)
            .await
            .map_err(map_tg_cancel)
    }

    async fn edit_message_caption(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        caption: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .edit_message_caption(
                bot_token,
                chat_id,
                message_id,
                caption,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_document(
        &self,
        bot_token: &str,
        chat_id: i64,
        bytes: Vec<u8>,
        file_name: &str,
        caption: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let chat_str = chat_id.to_string();
        let caption_opt = if caption.trim().is_empty() {
            None
        } else {
            Some(caption)
        };
        let cancel = CancelOnDrop::new();
        self.client
            .send_document(
                bot_token,
                SendDocumentRequest {
                    chat_id: &chat_str,
                    document_bytes: bytes,
                    file_name,
                    caption: caption_opt,
                    message_thread_id: None,
                },
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn delete_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .delete_message(
                bot_token,
                chat_id,
                message_id,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn create_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        name: &str,
        icon_color: Option<i32>,
        lane: SendLane,
    ) -> BotResult<TelegramForumTopicInfo> {
        let cancel = CancelOnDrop::new();
        self.client
            .create_forum_topic(
                bot_token,
                chat_id,
                name,
                icon_color,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn close_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .close_forum_topic(
                bot_token,
                chat_id,
                message_thread_id,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn reopen_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .reopen_forum_topic(
                bot_token,
                chat_id,
                message_thread_id,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn close_general_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .close_general_forum_topic(bot_token, chat_id, map_lane(lane), cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn hide_general_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .hide_general_forum_topic(bot_token, chat_id, map_lane(lane), cancel.token())
            .await
            .map_err(map_tg_cancel)
    }

    async fn pin_chat_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        disable_notification: bool,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .pin_chat_message(
                bot_token,
                chat_id,
                message_id,
                disable_notification,
                map_lane(lane),
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn answer_callback_query(
        &self,
        bot_token: &str,
        callback_id: &str,
        text: Option<&str>,
    ) -> BotResult<TelegramApiResult> {
        let cancel = CancelOnDrop::new();
        self.client
            .answer_callback_query(
                bot_token,
                callback_id,
                text,
                NetSendLane::Interactive,
                cancel.token(),
            )
            .await
            .map_err(map_tg_cancel)
    }

    async fn send_chat_action(
        &self,
        bot_token: &str,
        chat_id: i64,
        _action: &str,
    ) -> BotResult<()> {
        let cancel = CancelOnDrop::new();
        let _ = self
            .client
            .send_typing_action(bot_token, chat_id, cancel.token())
            .await
            .map_err(map_tg_cancel)?;
        Ok(())
    }

    fn is_private_recipient_blocked(&self, bot_token: &str, user_id: i64) -> bool {
        self.client.is_private_recipient_blocked(bot_token, user_id)
    }

    fn restore_private_recipient_blocked(&self, bot_token: &str, user_id: i64) {
        self.client
            .restore_private_recipient_blocked(bot_token, user_id);
    }

    fn clear_private_recipient_blocked(&self, bot_token: &str, user_id: i64) {
        self.client
            .clear_private_recipient_blocked(bot_token, user_id);
    }

    fn drain_newly_blocked_recipients(&self) -> Vec<(i64, DateTime<Utc>)> {
        std::mem::take(&mut *self.newly_blocked.lock())
    }
}

fn map_data_api_err(err: DataApiClientError) -> BotLogicError {
    match err {
        DataApiClientError::Canceled => BotLogicError::Cancelled,
        DataApiClientError::InvalidArgument(arg) => {
            BotLogicError::InvalidInput(arg.message.to_owned())
        }
        DataApiClientError::Api(api) => {
            let message = api.to_string();
            BotLogicError::DataApi {
                classification: api.classification,
                status_code: api.status_code.map(|s| s.as_u16()),
                retry_after_secs: api.retry_after.map(|d| d.as_secs()),
                message,
            }
        }
    }
}

const REGION_CACHE_TTL: Duration = Duration::from_secs(30);
const SUBSCRIPTION_CACHE_TTL: Duration = Duration::from_secs(15);
const SUBSCRIPTION_CACHE_MAX_ENTRIES: usize = 2048;

type RegionCacheMap = Arc<Mutex<HashMap<String, (Instant, DtekDataApiRegionSchedule)>>>;
type SubscriptionCacheMap = Arc<Mutex<HashMap<(i64, i64), (Instant, DtekDataApiSubscription)>>>;

/// Concrete [`DataApiPort`] backed by `dtek-net::DtekDataApiClient` (routed through `ProviderProxy`).
///
/// Maintains short-TTL in-memory read caches for region schedules (30s) and personal subscriptions
/// (15s), invalidated immediately on mutations, regional probes, and `/telegram/changes` hints so
/// freshness is preserved while eliminating duplicate cross-task HTTP GET bursts.
#[derive(Clone)]
pub struct DataApiClientAdapter {
    client: Arc<DtekDataApiClient>,
    region_cache: RegionCacheMap,
    subscription_cache: SubscriptionCacheMap,
}

impl std::fmt::Debug for DataApiClientAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataApiClientAdapter")
            .field("client", &self.client)
            .finish()
    }
}

impl DataApiClientAdapter {
    pub fn from_options(options: &DtekDataApiOptions) -> BotResult<Self> {
        let client = DtekDataApiClient::create(
            &options.base_url,
            &options.service_token,
            Some(Duration::from_secs(30)),
        )
        .map_err(|err| BotLogicError::Configuration(err.to_string()))?;
        Ok(Self::from_client(Arc::new(client)))
    }

    pub fn from_client(client: Arc<DtekDataApiClient>) -> Self {
        Self {
            client,
            region_cache: Arc::new(Mutex::new(HashMap::new())),
            subscription_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[must_use]
    pub fn inner(&self) -> &DtekDataApiClient {
        &self.client
    }

    fn normalize_source_key(source_id: &str) -> String {
        source_id.trim().to_ascii_lowercase()
    }

    fn cache_subscription(&self, telegram_id: i64, sub: &DtekDataApiSubscription) {
        let sub_id = if sub.user_subscription_id > 0 {
            sub.user_subscription_id
        } else {
            sub.id
        };
        if sub_id <= 0 {
            return;
        }
        let now = Instant::now();
        let mut guard = self.subscription_cache.lock();
        if guard.len() >= SUBSCRIPTION_CACHE_MAX_ENTRIES
            && !guard.contains_key(&(telegram_id, sub_id))
        {
            guard.retain(|_, (ts, _)| now.saturating_duration_since(*ts) < SUBSCRIPTION_CACHE_TTL);
            if guard.len() >= SUBSCRIPTION_CACHE_MAX_ENTRIES {
                guard.clear();
            }
        }
        guard.insert((telegram_id, sub_id), (now, sub.clone()));
    }
}

#[async_trait]
impl DataApiPort for DataApiClientAdapter {
    async fn get_bot_metadata(&self) -> BotResult<DtekDataApiBotMetadata> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_bot_metadata(cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn get_bootstrap(&self) -> BotResult<DtekDataApiBootstrapStatus> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_bootstrap(cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn submit_bootstrap(
        &self,
        request: &DtekDataApiBootstrapRequest,
    ) -> BotResult<DtekDataApiBootstrapStatus> {
        let cancel = CancelOnDrop::new();
        self.client
            .bootstrap_subscriptions(request, cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn get_user(&self, telegram_id: i64) -> BotResult<DtekDataApiUser> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_user(telegram_id, cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn ensure_user(
        &self,
        telegram_id: i64,
        profile: Option<&DtekDataApiUserProfile>,
    ) -> BotResult<DtekDataApiUser> {
        let default_profile = DtekDataApiUserProfile::default();
        let cancel = CancelOnDrop::new();
        self.client
            .upsert_user(
                telegram_id,
                profile.unwrap_or(&default_profile),
                cancel.token(),
            )
            .await
            .map_err(map_data_api_err)
    }

    async fn get_subscriptions(
        &self,
        telegram_id: i64,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSubscriptionsPage> {
        let cancel = CancelOnDrop::new();
        let page = self
            .client
            .get_subscriptions(telegram_id, limit, offset, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        for sub in &page.subscriptions {
            self.cache_subscription(telegram_id, sub);
        }
        Ok(page)
    }

    async fn get_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription> {
        {
            let guard = self.subscription_cache.lock();
            if let Some((ts, cached)) = guard.get(&(telegram_id, subscription_id)) {
                if ts.elapsed() < SUBSCRIPTION_CACHE_TTL {
                    return Ok(cached.clone());
                }
            }
        }
        let cancel = CancelOnDrop::new();
        let sub = self
            .client
            .get_subscription(telegram_id, subscription_id, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        self.cache_subscription(telegram_id, &sub);
        Ok(sub)
    }

    async fn get_subscription_fresh(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription> {
        // Never repopulate the shared cache from a final pre-send check. An
        // invalidation may race the response.
        let cancel = CancelOnDrop::new();
        self.client
            .get_subscription(telegram_id, subscription_id, cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn create_subscription(
        &self,
        telegram_id: i64,
        request: &DtekDataApiSubscriptionCreate,
    ) -> BotResult<DtekDataApiSubscriptionCreateResult> {
        let cancel = CancelOnDrop::new();
        let res = self
            .client
            .add_subscription(telegram_id, request, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        if let Some(sub) = res.subscription.as_ref() {
            self.cache_subscription(telegram_id, sub);
        }
        Ok(res)
    }

    async fn update_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        request: &DtekDataApiSubscriptionUpdate,
    ) -> BotResult<DtekDataApiSubscription> {
        let cancel = CancelOnDrop::new();
        let sub = self
            .client
            .update_subscription(telegram_id, subscription_id, request, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        self.cache_subscription(telegram_id, &sub);
        Ok(sub)
    }

    async fn delete_subscription(&self, telegram_id: i64, subscription_id: i64) -> BotResult<()> {
        let cancel = CancelOnDrop::new();
        self.client
            .delete_subscription(telegram_id, subscription_id, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        self.subscription_cache
            .lock()
            .remove(&(telegram_id, subscription_id));
        Ok(())
    }

    async fn import_subscriptions(
        &self,
        telegram_id: i64,
        request: &DtekDataApiImportRequest,
    ) -> BotResult<DtekDataApiImportResult> {
        let cancel = CancelOnDrop::new();
        let res = self
            .client
            .import_subscriptions(telegram_id, request, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        self.invalidate_subscription_cache(telegram_id, None);
        Ok(res)
    }

    async fn report_telegram_status(
        &self,
        telegram_id: i64,
        blocked: bool,
    ) -> BotResult<DtekDataApiTelegramStatusResult> {
        let cancel = CancelOnDrop::new();
        let res = self
            .client
            .report_telegram_status(telegram_id, blocked, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        self.invalidate_subscription_cache(telegram_id, None);
        Ok(res)
    }

    async fn get_setup_address_state(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
    ) -> BotResult<Option<DtekDataApiSubscription>> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_setup_address_state(source_id, settlement, street, building, cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn get_region(&self, source_id: &str) -> BotResult<DtekDataApiRegionSchedule> {
        let key = Self::normalize_source_key(source_id);
        {
            let guard = self.region_cache.lock();
            if let Some((ts, cached)) = guard.get(&key) {
                if ts.elapsed() < REGION_CACHE_TTL {
                    return Ok(cached.clone());
                }
            }
        }
        let cancel = CancelOnDrop::new();
        let region = self
            .client
            .get_region(source_id, cancel.token())
            .await
            .map_err(map_data_api_err)?;
        self.region_cache
            .lock()
            .insert(key, (Instant::now(), region.clone()));
        Ok(region)
    }

    async fn get_settlements(
        &self,
        source_id: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSettlementsPage> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_settlements(
                source_id,
                query.unwrap_or(""),
                limit,
                offset,
                cancel.token(),
            )
            .await
            .map_err(map_data_api_err)
    }

    async fn get_streets(
        &self,
        source_id: &str,
        settlement: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiStreetsPage> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_streets(
                source_id,
                settlement,
                query.unwrap_or(""),
                limit,
                offset,
                cancel.token(),
            )
            .await
            .map_err(map_data_api_err)
    }

    async fn get_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiBuildingsPage> {
        let cancel = CancelOnDrop::new();
        self.client
            .get_buildings(
                source_id,
                settlement,
                street,
                query.unwrap_or(""),
                CatalogPage { limit, offset },
                cancel.token(),
            )
            .await
            .map_err(map_data_api_err)
    }

    async fn create_street_watch(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> BotResult<DtekDataApiStreetWatch> {
        let cancel = CancelOnDrop::new();
        self.client
            .ensure_street_watch(source_id, settlement, street, 600, cancel.token())
            .await
            .map_err(map_data_api_err)
    }

    async fn get_telegram_changes(
        &self,
        cursor: Option<&DataApiChangeCursor>,
    ) -> BotResult<DataApiChangePage> {
        let net_cursor = cursor.map(|c| NetChangeCursor {
            epoch: c.epoch.trim().parse::<i64>().unwrap_or(0),
            regional: c.regional,
            address: c.address,
        });
        let cancel = CancelOnDrop::new();
        let page = self
            .client
            .get_telegram_changes(net_cursor.as_ref(), cancel.token())
            .await
            .map_err(map_data_api_err)?;
        Ok(DataApiChangePage {
            cursor: DataApiChangeCursor {
                epoch: page.cursor.epoch.to_string(),
                regional: page.cursor.regional,
                address: page.cursor.address,
            },
            reset: page.reset,
            regions: page
                .regions
                .into_iter()
                .map(|h| DataApiChangeHint {
                    target: h.target,
                    version: h.version,
                    observed_at: h.observed_at,
                })
                .collect(),
            addresses: page
                .addresses
                .into_iter()
                .map(|h| DataApiChangeHint {
                    target: h.target,
                    version: h.version,
                    observed_at: h.observed_at,
                })
                .collect(),
        })
    }

    fn invalidate_region_cache(&self, source_id: &str) {
        let key = Self::normalize_source_key(source_id);
        if key.is_empty() {
            self.region_cache.lock().clear();
        } else {
            self.region_cache.lock().remove(&key);
        }
    }

    fn invalidate_subscription_cache(&self, telegram_id: i64, subscription_id: Option<i64>) {
        let mut guard = self.subscription_cache.lock();
        match subscription_id {
            Some(sid) => {
                guard.remove(&(telegram_id, sid));
            }
            None => {
                guard.retain(|(tid, _), _| *tid != telegram_id);
            }
        }
    }

    fn invalidate_subscription_cache_by_address(&self, address_id: &str) {
        let trimmed = address_id.trim();
        let mut guard = self.subscription_cache.lock();
        if trimmed.is_empty() {
            guard.clear();
        } else {
            guard.retain(|_, (_, sub)| {
                sub.address_id
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|aid| !aid.is_empty() && aid != trimmed)
            });
        }
    }

    fn invalidate_all_caches(&self) {
        self.region_cache.lock().clear();
        self.subscription_cache.lock().clear();
    }
}

fn map_collector_err(err: CollectorError) -> BotLogicError {
    match err {
        CollectorError::Canceled => BotLogicError::Cancelled,
        other => BotLogicError::Collector(other.to_string()),
    }
}

/// Concrete [`ScheduleCollectorPort`] backed by `dtek-net::CompositeScheduleCollector`
/// (native Mykolaiv REST API + pluggable direct DTEK hook per ADR-002).
#[derive(Clone)]
pub struct CompositeScheduleCollectorAdapter {
    collector: Arc<CompositeScheduleCollector>,
}

impl std::fmt::Debug for CompositeScheduleCollectorAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeScheduleCollectorAdapter")
            .finish_non_exhaustive()
    }
}

impl CompositeScheduleCollectorAdapter {
    pub fn create_default() -> BotResult<Self> {
        let coordinator = Arc::new(DtekRequestCoordinator::new());
        let mykolaiv = MykolaivClient::create(Some(coordinator))
            .map_err(|err| BotLogicError::Collector(err.to_string()))?;
        Ok(Self {
            collector: Arc::new(CompositeScheduleCollector::new(
                mykolaiv.with_tomorrow_confirmation(),
            )),
        })
    }

    pub fn from_collector(collector: Arc<CompositeScheduleCollector>) -> Self {
        Self { collector }
    }
}

#[async_trait]
impl ScheduleCollectorPort for CompositeScheduleCollectorAdapter {
    async fn warm_up(
        &self,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<()> {
        let base_str = base_data_dir.to_string_lossy();
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        self.collector
            .warm_up(options, &base_str, &token)
            .await
            .map_err(map_collector_err)
    }

    async fn fetch_region_snapshot(
        &self,
        region_id: &str,
        source_url: &str,
        affiliation: Option<&str>,
        include_city: bool,
        address_lookups: &[DtekAddressLookupRequest],
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekRegionSnapshot> {
        let base_str = base_data_dir.to_string_lossy();
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        self.collector
            .fetch_region_snapshot(
                &RegionSnapshotRequest {
                    region_id,
                    source_url,
                    region_affiliation: affiliation,
                    include_city,
                    lookups: address_lookups,
                    options,
                    base_data_directory: &base_str,
                },
                &token,
            )
            .await
            .map_err(map_collector_err)
    }

    async fn fetch_cities(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekValueCandidatesResult> {
        let base_str = base_data_dir.to_string_lossy();
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        self.collector
            .fetch_city_candidates(region_id, source_url, options, &base_str, &token)
            .await
            .map_err(map_collector_err)
    }

    async fn fetch_streets(
        &self,
        region_id: &str,
        source_url: &str,
        city: Option<&str>,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekStreetCatalogResult> {
        let base_str = base_data_dir.to_string_lossy();
        let city_str = city.unwrap_or("").trim();
        let include_city = !city_str.is_empty();
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        let candidates = self
            .collector
            .fetch_street_candidates(
                StreetCandidatesQuery {
                    region_id,
                    source_url,
                    include_city,
                    city: city_str,
                },
                options,
                &base_str,
                &token,
            )
            .await
            .map_err(map_collector_err)?;
        let mut streets_by_city = HashMap::new();
        if candidates.success {
            streets_by_city.insert(city_str.to_owned(), candidates.values);
        }
        Ok(DtekStreetCatalogResult {
            success: candidates.success,
            error: candidates.error,
            streets_by_city,
        })
    }

    async fn fetch_houses(
        &self,
        region_id: &str,
        source_url: &str,
        city: Option<&str>,
        street: &str,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekHouseCandidatesResult> {
        let base_str = base_data_dir.to_string_lossy();
        let city_str = city.unwrap_or("").trim();
        let include_city = !city_str.is_empty();
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        self.collector
            .fetch_house_candidates(
                HouseCandidatesQuery {
                    region_id,
                    source_url,
                    include_city,
                    city: city_str,
                    street,
                },
                options,
                &base_str,
                &token,
            )
            .await
            .map_err(map_collector_err)
    }
}
