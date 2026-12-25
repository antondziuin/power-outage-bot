//! Thread-safe in-memory test doubles for every trait in [`crate::ports`].
//!
//! Used by unit tests across `fsm`, `publication`, `data_api`, `admin`, `assistant`, and `engine`,
//! as well as external integration tests. Contains zero panics (`unwrap`/`expect`/`panic!`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;

use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::{
    AssistantAddressReply, BotDataApiBinding, BotDataApiBindingCutoverState,
    BotDataApiBindingParity, BotDataApiBootstrapCheckpoint, BotDataApiStatusClaim,
    BotDataApiTelegramTransition, BotPersistentState, ChannelSubscriptionState, DayMessageState,
    DtekAddressLookupRequest, DtekDataApiBootstrapRequest, DtekDataApiBootstrapStatus,
    DtekDataApiBotMetadata, DtekDataApiBuildingsPage, DtekDataApiImportRequest,
    DtekDataApiImportResult, DtekDataApiRegionSchedule, DtekDataApiSettlementsPage,
    DtekDataApiStreetWatch, DtekDataApiStreetsPage, DtekDataApiSubscription,
    DtekDataApiSubscriptionCreate, DtekDataApiSubscriptionCreateResult,
    DtekDataApiSubscriptionUpdate, DtekDataApiSubscriptionsPage, DtekDataApiTelegramStatusResult,
    DtekDataApiUser, DtekDataApiUserProfile, DtekHouseCandidatesResult, DtekRegionSnapshot,
    DtekStreetCatalogResult, DtekValueCandidatesResult, HouseOutageNotificationClaim,
    HouseOutageObservation, HouseOutageTargetReservation, HouseOutageTargetReservationResult,
    ResolvedAddressScheduleAddressStat, ResolvedAddressScheduleEntry,
    ResolvedAddressScheduleSubscriptionStat, ScheduleDeliveryMetric,
    ScheduleDeliveryRecipientSnapshot, ScheduleReminderClaim, ScheduleReminderOccurrence,
    TelegramApiResult, TelegramChatInfo, TelegramChatMemberCountInfo, TelegramChatMemberInfo,
    TelegramForumTopicInfo, TelegramMeInfo,
};
use dtek_core::schedule::ScheduleDayChanges;

use crate::error::{BotLogicError, BotResult};
use crate::ports::{
    AssistantPort, AssistantQueryRequest, BotPorts, BotStateStorePort, CommunityForumConfig,
    DataApiChangeCursor,
    DataApiChangeJob, DataApiChangePage, DataApiPort, DataApiStateStorePort, DayRendererPort,
    EditPhotoMediaRequest, FunnelStage, InlineButton, InteractiveSyncEnqueueOutcome,
    InteractiveSyncJob, ObserveReferenceScheduleRequest, OperationalStoresPort,
    PostAppearanceLaunchRow, ReferenceScheduleNotice, ReferenceScheduleNoticeClaim,
    RetentionPruneBatchResult, ScheduleCollectorPort, SendLane, SendPhotoRequest, SendTextRequest,
    TelegramPollOutcome, TelegramPort, TemplateEditorGrantRow, WebAppSubmissionRow,
};

/// Recorded Telegram API outgoing call for assertions.
#[derive(Debug, Clone)]
pub enum RecordedTelegramCall {
    SetMyCommands,
    SendText {
        chat_id: String,
        text: String,
        lane: SendLane,
        disable_notification: bool,
        reply_to: Option<i32>,
        thread_id: Option<i32>,
    },
    SendReplyKeyboard {
        chat_id: i64,
        text: String,
        buttons: Vec<String>,
    },
    SendInlineKeyboard {
        chat_id: i64,
        text: String,
        rows: Vec<Vec<InlineButton>>,
    },
    EditInlineKeyboard {
        chat_id: i64,
        message_id: i32,
        text: String,
        rows: Vec<Vec<InlineButton>>,
    },
    RemoveInlineKeyboard {
        chat_id: i64,
        message_id: i32,
    },
    SendPhoto {
        thread_id: Option<i32>,
        chat_id: String,
        file_name: String,
        caption: String,
        lane: SendLane,
        disable_notification: bool,
    },
    EditPhotoMedia {
        chat_id: String,
        message_id: i32,
        file_name: String,
        caption: String,
    },
    EditMessageCaption {
        chat_id: String,
        message_id: i32,
        caption: String,
    },
    SendDocument {
        chat_id: i64,
        file_name: String,
        caption: String,
        bytes_len: usize,
    },
    DeleteMessage {
        chat_id: String,
        message_id: i32,
    },
    CreateForumTopic {
        chat_id: String,
        name: String,
        icon_color: Option<i32>,
    },
    CloseForumTopic {
        chat_id: String,
        message_thread_id: i32,
    },
    ReopenForumTopic {
        chat_id: String,
        message_thread_id: i32,
    },
    CloseGeneralForumTopic {
        chat_id: String,
    },
    HideGeneralForumTopic {
        chat_id: String,
    },
    PinChatMessage {
        chat_id: String,
        message_id: i32,
        disable_notification: bool,
    },
    AnswerCallback {
        callback_id: String,
        text: Option<String>,
    },
    SendChatAction {
        chat_id: i64,
        action: String,
    },
}

/// Configurable in-memory `TelegramPort`.
pub struct MockTelegramPort {
    pub next_message_id: AtomicI32,
    pub next_thread_id: AtomicI32,
    pub bot_user_id: AtomicI64,
    pub calls: Mutex<Vec<RecordedTelegramCall>>,
    pub poll_queue: Mutex<VecDeque<TelegramPollOutcome>>,
    pub delete_results: Mutex<VecDeque<TelegramApiResult>>,
    pub blocked_users: Mutex<HashMap<i64, DateTime<Utc>>>,
    pub newly_blocked: Mutex<Vec<(i64, DateTime<Utc>)>>,
    pub chats: Mutex<HashMap<String, TelegramChatInfo>>,
    pub chat_members: Mutex<HashMap<(String, i64), TelegramChatMemberInfo>>,
    pub chat_member_counts: Mutex<HashMap<String, TelegramChatMemberCountInfo>>,
    pub get_chat_calls: Mutex<Vec<String>>,
    pub get_chat_member_count_calls: Mutex<Vec<String>>,
    pub fail_chats_403: Mutex<Vec<String>>,
    pub fail_chats_not_found: Mutex<Vec<String>>,
}

impl Default for MockTelegramPort {
    fn default() -> Self {
        Self {
            next_message_id: AtomicI32::new(100),
            next_thread_id: AtomicI32::new(10),
            bot_user_id: AtomicI64::new(999_001),
            calls: Mutex::new(Vec::new()),
            poll_queue: Mutex::new(VecDeque::new()),
            delete_results: Mutex::new(VecDeque::new()),
            blocked_users: Mutex::new(HashMap::new()),
            newly_blocked: Mutex::new(Vec::new()),
            chats: Mutex::new(HashMap::new()),
            chat_members: Mutex::new(HashMap::new()),
            chat_member_counts: Mutex::new(HashMap::new()),
            get_chat_calls: Mutex::new(Vec::new()),
            get_chat_member_count_calls: Mutex::new(Vec::new()),
            fail_chats_403: Mutex::new(Vec::new()),
            fail_chats_not_found: Mutex::new(Vec::new()),
        }
    }
}

impl MockTelegramPort {
    fn check_chat_failure(&self, chat_id: &str) -> Option<TelegramApiResult> {
        if self.fail_chats_403.lock().iter().any(|c| c == chat_id) {
            if let Ok(uid) = chat_id.parse::<i64>() {
                if uid > 0 {
                    let now = Utc::now();
                    self.blocked_users.lock().insert(uid, now);
                    self.newly_blocked.lock().push((uid, now));
                }
            }
            return Some(TelegramApiResult::failed(
                Some(403),
                Some("Forbidden: bot was blocked by the user".into()),
                None,
                true,
            ));
        }
        if self
            .fail_chats_not_found
            .lock()
            .iter()
            .any(|c| c == chat_id)
        {
            return Some(TelegramApiResult::failed(
                Some(400),
                Some("Bad Request: chat not found".into()),
                None,
                true,
            ));
        }
        None
    }

    fn ok_message(&self) -> TelegramApiResult {
        let id = self.next_message_id.fetch_add(1, Ordering::SeqCst);
        TelegramApiResult::ok(Some(200), Some(id), None)
    }

    /// Returns a cloned snapshot of all recorded outgoing Telegram calls.
    #[must_use]
    pub fn recorded_calls(&self) -> Vec<RecordedTelegramCall> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl TelegramPort for MockTelegramPort {
    async fn download_voice(&self, _: &str, _: &str) -> Option<Vec<u8>> {
        Some(b"OggS".to_vec())
    }
    async fn poll_updates(
        &self,
        _bot_token: &str,
        _offset: i64,
        _timeout_seconds: i32,
    ) -> BotResult<TelegramPollOutcome> {
        if let Some(next) = self.poll_queue.lock().pop_front() {
            Ok(next)
        } else {
            Ok(TelegramPollOutcome {
                success: true,
                updates: Vec::new(),
                status_code: Some(200),
                failure_code: None,
                retry_after: None,
            })
        }
    }

    async fn set_my_commands(&self, _bot_token: &str) -> BotResult<TelegramApiResult> {
        self.calls.lock().push(RecordedTelegramCall::SetMyCommands);
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn get_me(&self, _bot_token: &str) -> BotResult<TelegramMeInfo> {
        Ok(TelegramMeInfo {
            success: true,
            bot_user_id: Some(self.bot_user_id.load(Ordering::SeqCst)),
            error_text: None,
            status_code: Some(200),
        })
    }

    async fn get_chat(&self, _bot_token: &str, chat_id: &str) -> BotResult<TelegramChatInfo> {
        self.get_chat_calls.lock().push(chat_id.to_string());
        if let Some(info) = self.chats.lock().get(chat_id).cloned() {
            return Ok(info);
        }
        Ok(TelegramChatInfo {
            success: true,
            chat_id: Some(chat_id.to_string()),
            chat_type: Some(if chat_id.starts_with('-') {
                "channel".into()
            } else {
                "private".into()
            }),
            title: Some(format!("Chat {chat_id}")),
            username: None,
            is_forum: None,
            error_text: None,
            status_code: Some(200),
        })
    }

    async fn get_chat_member(
        &self,
        _bot_token: &str,
        chat_id: &str,
        user_id: i64,
    ) -> BotResult<TelegramChatMemberInfo> {
        if let Some(info) = self
            .chat_members
            .lock()
            .get(&(chat_id.to_string(), user_id))
            .cloned()
        {
            return Ok(info);
        }
        Ok(TelegramChatMemberInfo {
            success: true,
            status: Some("administrator".into()),
            can_manage_topics: Some(true),
            can_pin_messages: Some(true),
            can_post_messages: Some(true),
            error_text: None,
            status_code: Some(200),
        })
    }

    async fn get_chat_member_count(
        &self,
        _bot_token: &str,
        chat_id: &str,
    ) -> BotResult<TelegramChatMemberCountInfo> {
        self.get_chat_member_count_calls
            .lock()
            .push(chat_id.to_string());
        if let Some(info) = self.chat_member_counts.lock().get(chat_id).cloned() {
            return Ok(info);
        }
        Ok(TelegramChatMemberCountInfo {
            success: true,
            member_count: Some(10),
            error_text: None,
            status_code: Some(200),
        })
    }

    async fn send_text(
        &self,
        _bot_token: &str,
        request: SendTextRequest,
    ) -> BotResult<TelegramApiResult> {
        if let Some(fail) = self.check_chat_failure(&request.chat_id) {
            return Ok(fail);
        }
        self.calls.lock().push(RecordedTelegramCall::SendText {
            chat_id: request.chat_id,
            text: request.text,
            lane: request.lane,
            disable_notification: request.disable_notification,
            reply_to: request.reply_to_message_id,
            thread_id: request.message_thread_id,
        });
        Ok(self.ok_message())
    }

    async fn send_reply_keyboard(
        &self,
        _bot_token: &str,
        chat_id: i64,
        text: &str,
        buttons: &[String],
        _one_time_keyboard: bool,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        if let Some(fail) = self.check_chat_failure(&chat_id.to_string()) {
            return Ok(fail);
        }
        self.calls
            .lock()
            .push(RecordedTelegramCall::SendReplyKeyboard {
                chat_id,
                text: text.to_string(),
                buttons: buttons.to_vec(),
            });
        Ok(self.ok_message())
    }

    async fn send_inline_keyboard(
        &self,
        _bot_token: &str,
        chat_id: i64,
        text: &str,
        rows: &[Vec<InlineButton>],
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        if let Some(fail) = self.check_chat_failure(&chat_id.to_string()) {
            return Ok(fail);
        }
        self.calls
            .lock()
            .push(RecordedTelegramCall::SendInlineKeyboard {
                chat_id,
                text: text.to_string(),
                rows: rows.to_vec(),
            });
        Ok(self.ok_message())
    }

    async fn edit_inline_keyboard(
        &self,
        _bot_token: &str,
        chat_id: i64,
        message_id: i32,
        text: &str,
        rows: &[Vec<InlineButton>],
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::EditInlineKeyboard {
                chat_id,
                message_id,
                text: text.to_string(),
                rows: rows.to_vec(),
            });
        Ok(TelegramApiResult::ok(Some(200), Some(message_id), None))
    }

    async fn remove_inline_keyboard(
        &self,
        _bot_token: &str,
        chat_id: i64,
        message_id: i32,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::RemoveInlineKeyboard {
                chat_id,
                message_id,
            });
        Ok(TelegramApiResult::ok(Some(200), Some(message_id), None))
    }

    async fn send_photo(
        &self,
        _bot_token: &str,
        request: SendPhotoRequest,
    ) -> BotResult<TelegramApiResult> {
        if let Some(fail) = self.check_chat_failure(&request.chat_id) {
            return Ok(fail);
        }
        self.calls.lock().push(RecordedTelegramCall::SendPhoto {
            thread_id: request.message_thread_id,
            chat_id: request.chat_id,
            file_name: request.file_name,
            caption: request.caption,
            lane: request.lane,
            disable_notification: request.disable_notification,
        });
        Ok(self.ok_message())
    }

    async fn edit_photo_media(
        &self,
        _bot_token: &str,
        request: EditPhotoMediaRequest,
    ) -> BotResult<TelegramApiResult> {
        if let Some(fail) = self.check_chat_failure(&request.chat_id) {
            return Ok(fail);
        }
        self.calls
            .lock()
            .push(RecordedTelegramCall::EditPhotoMedia {
                chat_id: request.chat_id,
                message_id: request.message_id,
                file_name: request.file_name,
                caption: request.caption,
            });
        Ok(TelegramApiResult::ok(
            Some(200),
            Some(request.message_id),
            None,
        ))
    }

    async fn edit_message_caption(
        &self,
        _bot_token: &str,
        chat_id: &str,
        message_id: i32,
        caption: &str,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        if let Some(fail) = self.check_chat_failure(chat_id) {
            return Ok(fail);
        }
        self.calls
            .lock()
            .push(RecordedTelegramCall::EditMessageCaption {
                chat_id: chat_id.to_string(),
                message_id,
                caption: caption.to_string(),
            });
        Ok(TelegramApiResult::ok(Some(200), Some(message_id), None))
    }

    async fn send_document(
        &self,
        _bot_token: &str,
        chat_id: i64,
        bytes: Vec<u8>,
        file_name: &str,
        caption: &str,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls.lock().push(RecordedTelegramCall::SendDocument {
            chat_id,
            file_name: file_name.to_string(),
            caption: caption.to_string(),
            bytes_len: bytes.len(),
        });
        Ok(self.ok_message())
    }

    async fn delete_message(
        &self,
        _bot_token: &str,
        chat_id: &str,
        message_id: i32,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls.lock().push(RecordedTelegramCall::DeleteMessage {
            chat_id: chat_id.to_string(),
            message_id,
        });
        Ok(self
            .delete_results
            .lock()
            .pop_front()
            .unwrap_or_else(|| TelegramApiResult::ok(Some(200), None, None)))
    }

    async fn create_forum_topic(
        &self,
        _bot_token: &str,
        chat_id: &str,
        name: &str,
        icon_color: Option<i32>,
        _lane: SendLane,
    ) -> BotResult<TelegramForumTopicInfo> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::CreateForumTopic {
                chat_id: chat_id.to_string(),
                name: name.to_string(),
                icon_color,
            });
        let thread_id = self.next_thread_id.fetch_add(1, Ordering::SeqCst);
        Ok(TelegramForumTopicInfo {
            success: true,
            message_thread_id: Some(thread_id),
            name: Some(name.to_string()),
            error_text: None,
            status_code: Some(200),
        })
    }

    async fn close_forum_topic(
        &self,
        _bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::CloseForumTopic {
                chat_id: chat_id.to_string(),
                message_thread_id,
            });
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn reopen_forum_topic(
        &self,
        _bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::ReopenForumTopic {
                chat_id: chat_id.to_string(),
                message_thread_id,
            });
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn close_general_forum_topic(
        &self,
        _bot_token: &str,
        chat_id: &str,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::CloseGeneralForumTopic {
                chat_id: chat_id.to_string(),
            });
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn hide_general_forum_topic(
        &self,
        _bot_token: &str,
        chat_id: &str,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::HideGeneralForumTopic {
                chat_id: chat_id.to_string(),
            });
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn pin_chat_message(
        &self,
        _bot_token: &str,
        chat_id: &str,
        message_id: i32,
        disable_notification: bool,
        _lane: SendLane,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::PinChatMessage {
                chat_id: chat_id.to_string(),
                message_id,
                disable_notification,
            });
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn answer_callback_query(
        &self,
        _bot_token: &str,
        callback_id: &str,
        text: Option<&str>,
    ) -> BotResult<TelegramApiResult> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::AnswerCallback {
                callback_id: callback_id.to_string(),
                text: text.map(str::to_string),
            });
        Ok(TelegramApiResult::ok(Some(200), None, None))
    }

    async fn send_chat_action(
        &self,
        _bot_token: &str,
        chat_id: i64,
        action: &str,
    ) -> BotResult<()> {
        self.calls
            .lock()
            .push(RecordedTelegramCall::SendChatAction {
                chat_id,
                action: action.to_string(),
            });
        Ok(())
    }

    fn is_private_recipient_blocked(&self, _bot_token: &str, user_id: i64) -> bool {
        self.blocked_users.lock().contains_key(&user_id)
    }

    fn restore_private_recipient_blocked(&self, _bot_token: &str, user_id: i64) {
        self.blocked_users.lock().insert(user_id, Utc::now());
    }

    fn clear_private_recipient_blocked(&self, _bot_token: &str, user_id: i64) {
        self.blocked_users.lock().remove(&user_id);
    }

    fn drain_newly_blocked_recipients(&self) -> Vec<(i64, DateTime<Utc>)> {
        let mut guard = self.newly_blocked.lock();
        std::mem::take(&mut *guard)
    }
}

/// Synthetic Data API error returned by [`MockDataApiPort`] when configured.
#[derive(Debug, Clone)]
pub struct MockDataApiError {
    pub classification: String,
    pub status_code: Option<u16>,
    pub retry_after_secs: Option<u64>,
    pub message: String,
}

/// Configurable in-memory `DataApiPort`.
#[derive(Default)]
pub struct MockDataApiPort {
    pub setup_building: Mutex<Option<DtekDataApiSubscription>>,
    pub bot_metadata: Mutex<DtekDataApiBotMetadata>,
    pub bootstrap_status: Mutex<DtekDataApiBootstrapStatus>,
    pub users: Mutex<HashMap<i64, DtekDataApiUser>>,
    pub subscriptions: Mutex<HashMap<i64, Vec<DtekDataApiSubscription>>>,
    pub regions: Mutex<HashMap<String, DtekDataApiRegionSchedule>>,
    pub settlements: Mutex<HashMap<String, Vec<String>>>,
    pub streets: Mutex<HashMap<(String, String), Vec<String>>>,
    pub buildings: Mutex<HashMap<(String, String, String), Vec<String>>>,
    pub change_pages: Mutex<VecDeque<DataApiChangePage>>,
    pub reported_statuses: Mutex<Vec<(i64, bool)>>,
    pub region_error: Mutex<Option<MockDataApiError>>,
    pub fresh_subscription_errors: Mutex<VecDeque<Option<MockDataApiError>>>,
    pub get_region_calls: Mutex<Vec<String>>,
}

#[async_trait]
impl DataApiPort for MockDataApiPort {
    async fn get_bot_metadata(&self) -> BotResult<DtekDataApiBotMetadata> {
        Ok(self.bot_metadata.lock().clone())
    }

    async fn get_bootstrap(&self) -> BotResult<DtekDataApiBootstrapStatus> {
        Ok(self.bootstrap_status.lock().clone())
    }

    async fn submit_bootstrap(
        &self,
        request: &DtekDataApiBootstrapRequest,
    ) -> BotResult<DtekDataApiBootstrapStatus> {
        let status = DtekDataApiBootstrapStatus {
            completed: true,
            bot_id: Some(request.bot_id),
            bootstrap_id: Some(request.bootstrap_id.clone()),
            result: None,
        };
        *self.bootstrap_status.lock() = status.clone();
        Ok(status)
    }

    async fn get_user(&self, telegram_id: i64) -> BotResult<DtekDataApiUser> {
        self.users
            .lock()
            .get(&telegram_id)
            .cloned()
            .ok_or_else(|| BotLogicError::DataApi {
                classification: "not_found".into(),
                status_code: Some(404),
                retry_after_secs: None,
                message: "user not found".into(),
            })
    }

    async fn ensure_user(
        &self,
        telegram_id: i64,
        profile: Option<&DtekDataApiUserProfile>,
    ) -> BotResult<DtekDataApiUser> {
        let mut users = self.users.lock();
        let entry = users.entry(telegram_id).or_insert_with(|| DtekDataApiUser {
            id: telegram_id,
            telegram_id,
            first_name: profile.map(|p| p.first_name.clone()).unwrap_or_default(),
            last_name: profile.map(|p| p.last_name.clone()).unwrap_or_default(),
            username: profile.map(|p| p.username.clone()).unwrap_or_default(),
            language_code: profile.map(|p| p.language_code.clone()).unwrap_or_default(),
            address_limit: 3,
            address_count: 0,
            enabled: true,
            telegram_blocked_at: None,
        });
        Ok(entry.clone())
    }

    async fn get_subscriptions(
        &self,
        telegram_id: i64,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSubscriptionsPage> {
        let user = self
            .users
            .lock()
            .get(&telegram_id)
            .cloned()
            .unwrap_or_else(|| DtekDataApiUser {
                id: telegram_id,
                telegram_id,
                address_limit: 3,
                enabled: true,
                ..DtekDataApiUser::default()
            });
        let all = self
            .subscriptions
            .lock()
            .get(&telegram_id)
            .cloned()
            .unwrap_or_default();
        let start = offset.max(0) as usize;
        let lim = limit.max(1) as usize;
        let slice: Vec<DtekDataApiSubscription> =
            all.iter().skip(start).take(lim).cloned().collect();
        let next_offset = if start + slice.len() < all.len() {
            Some((start + slice.len()) as i32)
        } else {
            None
        };
        Ok(DtekDataApiSubscriptionsPage {
            user,
            subscriptions: slice,
            total: all.len() as i32,
            next_offset,
        })
    }

    async fn get_subscription_fresh(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription> {
        if let Some(err) = self.fresh_subscription_errors.lock().pop_front().flatten() {
            return Err(BotLogicError::DataApi {
                classification: err.classification,
                status_code: err.status_code,
                retry_after_secs: err.retry_after_secs,
                message: err.message,
            });
        }
        self.get_subscription(telegram_id, subscription_id).await
    }

    async fn get_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription> {
        self.subscriptions
            .lock()
            .get(&telegram_id)
            .and_then(|list| list.iter().find(|s| s.id == subscription_id).cloned())
            .ok_or_else(|| BotLogicError::DataApi {
                classification: "not_found".into(),
                status_code: Some(404),
                retry_after_secs: None,
                message: "subscription not found".into(),
            })
    }

    async fn create_subscription(
        &self,
        telegram_id: i64,
        request: &DtekDataApiSubscriptionCreate,
    ) -> BotResult<DtekDataApiSubscriptionCreateResult> {
        let mut map = self.subscriptions.lock();
        let list = map.entry(telegram_id).or_default();
        let next_id = list.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        let sub = DtekDataApiSubscription {
            id: next_id,
            user_subscription_id: next_id,
            source_id: request.source_id.clone(),
            settlement: request.settlement.clone(),
            street: request.street.clone(),
            building: request.building.clone(),
            label: request.label.clone(),
            enabled: request.enabled,
            monitoring_active: request.enabled,
            ..DtekDataApiSubscription::default()
        };
        list.push(sub.clone());
        Ok(DtekDataApiSubscriptionCreateResult {
            pending: false,
            subscription: Some(sub),
        })
    }

    async fn update_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        request: &DtekDataApiSubscriptionUpdate,
    ) -> BotResult<DtekDataApiSubscription> {
        let mut map = self.subscriptions.lock();
        let list = map.entry(telegram_id).or_default();
        let sub = list
            .iter_mut()
            .find(|s| s.id == subscription_id)
            .ok_or_else(|| BotLogicError::DataApi {
                classification: "not_found".into(),
                status_code: Some(404),
                retry_after_secs: None,
                message: "subscription not found".into(),
            })?;
        if let Some(label) = &request.label {
            sub.label = label.clone();
        }
        if let Some(enabled) = request.enabled {
            sub.enabled = enabled;
            sub.monitoring_active = enabled;
        }
        Ok(sub.clone())
    }

    async fn delete_subscription(&self, telegram_id: i64, subscription_id: i64) -> BotResult<()> {
        let mut map = self.subscriptions.lock();
        if let Some(list) = map.get_mut(&telegram_id) {
            list.retain(|s| s.id != subscription_id);
        }
        Ok(())
    }

    async fn import_subscriptions(
        &self,
        telegram_id: i64,
        request: &DtekDataApiImportRequest,
    ) -> BotResult<DtekDataApiImportResult> {
        Ok(DtekDataApiImportResult {
            telegram_id,
            dry_run: request.dry_run,
            can_apply: true,
            ..DtekDataApiImportResult::default()
        })
    }

    async fn report_telegram_status(
        &self,
        telegram_id: i64,
        blocked: bool,
    ) -> BotResult<DtekDataApiTelegramStatusResult> {
        self.reported_statuses.lock().push((telegram_id, blocked));
        Ok(DtekDataApiTelegramStatusResult {
            user_id: telegram_id,
            telegram_id,
            blocked,
            blocked_at: blocked.then(|| Utc::now().to_rfc3339()),
            paused_subscriptions: 0,
        })
    }

    async fn get_setup_address_state(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
    ) -> BotResult<Option<DtekDataApiSubscription>> {
        let row = self.setup_building.lock();
        Ok(row.as_ref().filter(|r| {
            r.source_id == source_id && r.settlement == settlement
                && r.street == street && r.building == building
        }).cloned())
    }

    async fn get_region(&self, source_id: &str) -> BotResult<DtekDataApiRegionSchedule> {
        self.get_region_calls.lock().push(source_id.to_string());
        if let Some(err) = self.region_error.lock().clone() {
            return Err(BotLogicError::DataApi {
                classification: err.classification,
                status_code: err.status_code,
                retry_after_secs: err.retry_after_secs,
                message: err.message,
            });
        }
        self.regions
            .lock()
            .get(source_id)
            .cloned()
            .ok_or_else(|| BotLogicError::DataApi {
                classification: "not_found".into(),
                status_code: Some(404),
                retry_after_secs: None,
                message: "region not found".into(),
            })
    }

    async fn get_settlements(
        &self,
        source_id: &str,
        _query: Option<&str>,
        _offset: i32,
        _limit: i32,
    ) -> BotResult<DtekDataApiSettlementsPage> {
        let list = self
            .settlements
            .lock()
            .get(source_id)
            .cloned()
            .unwrap_or_default();
        let total = list.len() as i32;
        Ok(DtekDataApiSettlementsPage {
            source_id: source_id.to_string(),
            settlements: list,
            total,
            required: source_id != "dtek-kyiv",
            ..DtekDataApiSettlementsPage::default()
        })
    }

    async fn get_streets(
        &self,
        source_id: &str,
        settlement: &str,
        _query: Option<&str>,
        _offset: i32,
        _limit: i32,
    ) -> BotResult<DtekDataApiStreetsPage> {
        let list = self
            .streets
            .lock()
            .get(&(source_id.to_string(), settlement.to_string()))
            .cloned()
            .unwrap_or_default();
        let total = list.len() as i32;
        Ok(DtekDataApiStreetsPage {
            source_id: source_id.to_string(),
            settlement: settlement.to_string(),
            streets: list,
            total,
            ..DtekDataApiStreetsPage::default()
        })
    }

    async fn get_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        _query: Option<&str>,
        _offset: i32,
        _limit: i32,
    ) -> BotResult<DtekDataApiBuildingsPage> {
        let list = self
            .buildings
            .lock()
            .get(&(
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
            ))
            .cloned()
            .unwrap_or_default();
        let total = list.len() as i32;
        Ok(DtekDataApiBuildingsPage {
            source_id: source_id.to_string(),
            settlement: settlement.to_string(),
            street: street.to_string(),
            buildings: list,
            total,
            ..DtekDataApiBuildingsPage::default()
        })
    }

    async fn create_street_watch(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> BotResult<DtekDataApiStreetWatch> {
        Ok(DtekDataApiStreetWatch {
            id: "watch-1".into(),
            source_id: source_id.to_string(),
            settlement: settlement.to_string(),
            street: street.to_string(),
            expires_at: None,
        })
    }

    async fn get_telegram_changes(
        &self,
        cursor: Option<&DataApiChangeCursor>,
    ) -> BotResult<DataApiChangePage> {
        if let Some(page) = self.change_pages.lock().pop_front() {
            Ok(page)
        } else {
            Ok(DataApiChangePage {
                cursor: cursor.cloned().unwrap_or_default(),
                reset: false,
                regions: Vec::new(),
                addresses: Vec::new(),
            })
        }
    }
}

/// Configurable in-memory `ScheduleCollectorPort`.
#[derive(Default)]
pub struct MockScheduleCollectorPort {
    pub snapshots: Mutex<HashMap<String, DtekRegionSnapshot>>,
    pub cities: Mutex<HashMap<String, Vec<String>>>,
    pub streets: Mutex<HashMap<String, Vec<String>>>,
    pub houses: Mutex<HashMap<String, Vec<String>>>,
}

#[async_trait]
impl ScheduleCollectorPort for MockScheduleCollectorPort {
    async fn warm_up(
        &self,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn fetch_region_snapshot(
        &self,
        region_id: &str,
        _source_url: &str,
        _affiliation: Option<&str>,
        _include_city: bool,
        _address_lookups: &[DtekAddressLookupRequest],
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<DtekRegionSnapshot> {
        Ok(self
            .snapshots
            .lock()
            .get(region_id)
            .cloned()
            .unwrap_or_else(|| DtekRegionSnapshot::failed("mock snapshot not configured")))
    }

    async fn fetch_cities(
        &self,
        region_id: &str,
        _source_url: &str,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<DtekValueCandidatesResult> {
        let values = self
            .cities
            .lock()
            .get(region_id)
            .cloned()
            .unwrap_or_default();
        Ok(DtekValueCandidatesResult {
            success: true,
            error: None,
            values,
        })
    }

    async fn fetch_streets(
        &self,
        region_id: &str,
        _source_url: &str,
        city: Option<&str>,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<DtekStreetCatalogResult> {
        let values = self
            .streets
            .lock()
            .get(region_id)
            .cloned()
            .unwrap_or_default();
        let mut map = HashMap::new();
        map.insert(city.unwrap_or("").to_string(), values);
        Ok(DtekStreetCatalogResult {
            success: true,
            error: None,
            streets_by_city: map,
        })
    }

    async fn fetch_houses(
        &self,
        region_id: &str,
        _source_url: &str,
        _city: Option<&str>,
        _street: &str,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<DtekHouseCandidatesResult> {
        let houses = self
            .houses
            .lock()
            .get(region_id)
            .cloned()
            .unwrap_or_default();
        Ok(DtekHouseCandidatesResult {
            success: true,
            error: None,
            houses,
        })
    }
}

/// Recorded invocation against [`MockDayRendererPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRenderCall {
    pub is_all_groups: bool,
    pub group_key: Option<String>,
    pub day_epoch: i64,
    pub schedule_changes: Option<BTreeMap<String, ScheduleDayChanges>>,
}

/// In-memory `DayRendererPort` returning a valid minimal 1x1 PNG header.
#[derive(Default)]
pub struct MockDayRendererPort {
    pub offline: std::sync::atomic::AtomicBool,
    pub rendered_labels: Mutex<Vec<String>>,
    pub render_count: AtomicI32,
    pub calls: Mutex<Vec<RecordedRenderCall>>,
}

fn minimal_png_bytes() -> Vec<u8> {
    // Valid 8-byte PNG signature + 16-byte IHDR dimensions (1x1) sufficient for unit tests.
    vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 1, 0, 0, 0,
        1, 8, 2, 0, 0, 0,
    ]
}

#[async_trait]
impl DayRendererPort for MockDayRendererPort {
    async fn render_withdrawal(
        &self,
        _day: chrono::NaiveDate,
        _options: &TelegramChannelOutageBotOptions,
        _base: &Path,
    ) -> BotResult<Option<Vec<u8>>> {
        Ok(Some(minimal_png_bytes()))
    }

    async fn warm_up(
        &self,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn render_personal(
        &self,
        _schedule_json: &str,
        group_key: &str,
        day_epoch: i64,
        address_label: &str,
        _subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<Vec<u8>> {
        self.rendered_labels.lock().push(address_label.to_owned());
        if self.offline.load(Ordering::Relaxed) {
            return Err(crate::error::BotLogicError::Configuration(
                "Renderer offline".into(),
            ));
        }
        self.render_count.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().push(RecordedRenderCall {
            is_all_groups: false,
            group_key: Some(group_key.to_owned()),
            day_epoch,
            schedule_changes: schedule_changes.cloned(),
        });
        Ok(minimal_png_bytes())
    }

    async fn render_all_groups(
        &self,
        _schedule_json: &str,
        day_epoch: i64,
        _subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_dir: &Path,
    ) -> BotResult<Vec<u8>> {
        if self.offline.load(Ordering::Relaxed) {
            return Err(crate::error::BotLogicError::Configuration(
                "Renderer offline".into(),
            ));
        }
        self.render_count.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().push(RecordedRenderCall {
            is_all_groups: true,
            group_key: None,
            day_epoch,
            schedule_changes: schedule_changes.cloned(),
        });
        Ok(minimal_png_bytes())
    }

    fn validate_custom_html(&self, html: &str) -> Result<String, String> {
        if html.contains("<script") {
            Err("script tags are forbidden".into())
        } else {
            Ok(html.to_string())
        }
    }

    fn image_template_identity(&self, subscription: &ChannelSubscriptionState) -> String {
        subscription
            .post_appearance_settings
            .as_ref()
            .map(|p| p.image_template_id.clone())
            .unwrap_or_else(|| "standard".into())
    }
}

/// In-memory `BotStateStorePort`.
#[derive(Default)]
pub struct MockBotStateStorePort {
    /// Fail one registration to exercise regional delivery isolation and retry accounting.
    pub fail_delivery_once: Mutex<Option<String>>,
    pub state: Mutex<Option<BotPersistentState>>,
    pub accepted_receipts: Mutex<HashMap<(i64, String), String>>,
    pub first_deliveries: Mutex<HashMap<String, (String, DateTime<Utc>)>>,
}

#[async_trait]
impl BotStateStorePort for MockBotStateStorePort {
    async fn try_load_state(&self, _db_path: &Path) -> BotResult<Option<BotPersistentState>> {
        Ok(self.state.lock().clone())
    }

    async fn save_state(&self, _db_path: &Path, state: &BotPersistentState) -> BotResult<()> {
        for receipt in state.pending_web_app_receipts.values() {
            self.accepted_receipts.lock().insert(
                (receipt.user_id, receipt.launch_id.clone()),
                receipt.payload_hash.clone(),
            );
        }
        *self.state.lock() = Some(state.clone());
        Ok(())
    }

    async fn save_polling_cursor(
        &self,
        _db_path: &Path,
        last_update_id: i64,
        stream_version: i32,
        finished_ahead_ids: &[i64],
    ) -> BotResult<()> {
        let mut guard = self.state.lock();
        let state = guard.get_or_insert_with(BotPersistentState::default);
        state.last_update_id = last_update_id;
        state.telegram_polling_stream_version = stream_version;
        state.finished_ahead_update_ids = finished_ahead_ids.iter().copied().collect();
        Ok(())
    }

    async fn save_publication_state(
        &self,
        db_path: &Path,
        state: &BotPersistentState,
        binding: Option<&BotDataApiBinding>,
    ) -> BotResult<Option<BotDataApiBinding>> {
        self.save_state(db_path, state).await?;
        Ok(binding.cloned())
    }

    async fn save_publication_day(
        &self,
        _db_path: &Path,
        subscription_id: &str,
        day_key: &str,
        day_state: &DayMessageState,
    ) -> BotResult<()> {
        let mut fail_once = self.fail_delivery_once.lock();
        if fail_once.as_deref() == Some(subscription_id) {
            *fail_once = None;
            return Err(crate::error::BotLogicError::Storage("test failure".into()));
        }
        drop(fail_once);
        let mut guard = self.state.lock();
        if let Some(state) = guard.as_mut() {
            if let Some(sub) = state.subscriptions.get_mut(subscription_id) {
                sub.day_messages
                    .insert(day_key.to_string(), day_state.clone());
            }
        }
        Ok(())
    }

    async fn delete_publication_day(
        &self,
        _db_path: &Path,
        subscription_id: &str,
        day_key: &str,
    ) -> BotResult<()> {
        let mut guard = self.state.lock();
        if let Some(state) = guard.as_mut() {
            if let Some(sub) = state.subscriptions.get_mut(subscription_id) {
                sub.day_messages.remove(day_key);
            }
        }
        Ok(())
    }

    async fn has_accepted_webapp_submission(
        &self,
        _db_path: &Path,
        user_id: i64,
        launch_id: &str,
        payload_hash: &str,
    ) -> BotResult<bool> {
        Ok(self
            .accepted_receipts
            .lock()
            .get(&(user_id, launch_id.to_string()))
            .is_some_and(|h| h == payload_hash))
    }

    async fn try_mark_assistant_first_delivery(
        &self,
        _db_path: &Path,
        subscription_id: &str,
        funnel_id: &str,
        accepted_at_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let mut map = self.first_deliveries.lock();
        if map.contains_key(subscription_id) {
            return Ok(false);
        }
        map.insert(
            subscription_id.to_string(),
            (funnel_id.to_string(), accepted_at_utc),
        );
        Ok(true)
    }
}

/// In-memory row mirroring `bot_data_api_address_fallback_notices`.
#[derive(Debug, Clone)]
pub struct MockReferenceNoticeRow {
    pub api_base_url: String,
    pub bot_id: i64,
    pub notice: ReferenceScheduleNotice,
    pub is_reference: bool,
    pub pending: bool,
    pub last_delivered_at_utc: Option<DateTime<Utc>>,
    pub next_attempt_at_utc: DateTime<Utc>,
    pub first_unconfirmed_at_utc: Option<DateTime<Utc>>,
    pub lease_token: Option<String>,
}

/// In-memory `DataApiStateStorePort`.
#[derive(Default)]
pub struct MockDataApiStateStorePort {
    pub checkpoint: Mutex<Option<BotDataApiBootstrapCheckpoint>>,
    pub bindings: Mutex<HashMap<String, BotDataApiBinding>>,
    pub cutovers: Mutex<Vec<BotDataApiBindingCutoverState>>,
    pub approvals: Mutex<HashMap<String, String>>,
    pub regional_activations: Mutex<HashMap<String, String>>,
    pub status_transitions: Mutex<VecDeque<BotDataApiStatusClaim>>,
    pub change_cursor: Mutex<Option<DataApiChangeCursor>>,
    pub change_jobs: Mutex<VecDeque<DataApiChangeJob>>,
    pub reference_notices: Mutex<BTreeMap<String, MockReferenceNoticeRow>>,
    lease_seq: AtomicI64,
}

#[async_trait]
impl DataApiStateStorePort for MockDataApiStateStorePort {
    async fn get_bootstrap(
        &self,
        _db_path: &Path,
        _api_base_url: &str,
        _bot_id: i64,
    ) -> BotResult<Option<BotDataApiBootstrapCheckpoint>> {
        Ok(self.checkpoint.lock().clone())
    }

    async fn save_bootstrap(
        &self,
        _db_path: &Path,
        checkpoint: &BotDataApiBootstrapCheckpoint,
    ) -> BotResult<()> {
        *self.checkpoint.lock() = Some(checkpoint.clone());
        Ok(())
    }

    async fn discard_rejected_bootstrap(
        &self,
        _db_path: &Path,
        expected: &BotDataApiBootstrapCheckpoint,
    ) -> BotResult<bool> {
        let mut guard = self.checkpoint.lock();
        if let Some(current) = guard.as_ref() {
            if current.phase == dtek_core::models::BotDataApiBootstrapPhase::Pending
                && current.bootstrap_id == expected.bootstrap_id
                && current.snapshot_hash == expected.snapshot_hash
                && current.submission_attempts == expected.submission_attempts
                && current.submission_attempts <= 1
            {
                *guard = None;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn get_bindings(
        &self,
        _db_path: &Path,
        _bot_id: i64,
    ) -> BotResult<HashMap<String, BotDataApiBinding>> {
        Ok(self.bindings.lock().clone())
    }

    async fn save_bindings(
        &self,
        _db_path: &Path,
        bindings: &[BotDataApiBinding],
    ) -> BotResult<()> {
        let mut map = self.bindings.lock();
        for b in bindings {
            map.insert(b.legacy_subscription_id.clone(), b.clone());
        }
        Ok(())
    }

    async fn backfill_binding_address_id(
        &self,
        _db_path: &Path,
        bot_id: i64,
        legacy_subscription_id: &str,
        address_id: &str,
    ) -> BotResult<bool> {
        let mut map = self.bindings.lock();
        let Some(binding) = map.get_mut(legacy_subscription_id) else {
            return Ok(false);
        };
        if binding.bot_id != bot_id
            || binding
                .address_id
                .as_deref()
                .is_some_and(|a| !a.trim().is_empty())
        {
            return Ok(false);
        }
        binding.address_id = Some(address_id.to_owned());
        let mut cutovers = self.cutovers.lock();
        for c in cutovers.iter_mut() {
            if c.binding.bot_id == bot_id
                && c.binding.legacy_subscription_id == legacy_subscription_id
                && c.binding
                    .address_id
                    .as_deref()
                    .is_none_or(|a| a.trim().is_empty())
            {
                c.binding.address_id = Some(address_id.to_owned());
            }
        }
        Ok(true)
    }

    async fn get_binding_cutovers(
        &self,
        _db_path: &Path,
        _api_base_url: &str,
        _bot_id: i64,
    ) -> BotResult<Vec<BotDataApiBindingCutoverState>> {
        Ok(self.cutovers.lock().clone())
    }

    async fn save_binding_readiness(
        &self,
        _db_path: &Path,
        api_base_url: &str,
        binding: &BotDataApiBinding,
        configuration_fingerprint: &str,
        ready: bool,
        reason: &str,
        parity: &BotDataApiBindingParity,
        checked_at_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let mut list = self.cutovers.lock();
        list.retain(|c| c.binding.legacy_subscription_id != binding.legacy_subscription_id);
        list.push(BotDataApiBindingCutoverState {
            api_base_url: api_base_url.to_string(),
            binding: binding.clone(),
            configuration_fingerprint: configuration_fingerprint.to_string(),
            ready,
            reason: reason.to_string(),
            parity: parity.clone(),
            last_checked_at_utc: checked_at_utc,
            activated_at_utc: None,
        });
        Ok(true)
    }

    async fn activate_binding(
        &self,
        _db_path: &Path,
        checkpoint: &BotDataApiBootstrapCheckpoint,
        binding: &BotDataApiBinding,
        configuration_fingerprint: &str,
        activated_at_utc: DateTime<Utc>,
    ) -> BotResult<Option<BotDataApiBindingCutoverState>> {
        let state = BotDataApiBindingCutoverState {
            api_base_url: checkpoint.api_base_url.clone(),
            binding: binding.clone(),
            configuration_fingerprint: configuration_fingerprint.to_string(),
            ready: true,
            reason: "activated".into(),
            parity: BotDataApiBindingParity::default(),
            last_checked_at_utc: activated_at_utc,
            activated_at_utc: Some(activated_at_utc),
        };
        let mut list = self.cutovers.lock();
        list.retain(|c| c.binding.legacy_subscription_id != binding.legacy_subscription_id);
        list.push(state.clone());
        Ok(Some(state))
    }

    async fn get_operator_approvals(
        &self,
        _db_path: &Path,
        _api_base_url: &str,
        _bot_id: i64,
    ) -> BotResult<HashMap<String, String>> {
        Ok(self.approvals.lock().clone())
    }

    async fn save_operator_approvals(
        &self,
        _db_path: &Path,
        _api_base_url: &str,
        _bot_id: i64,
        approvals: &HashMap<String, String>,
    ) -> BotResult<()> {
        let mut map = self.approvals.lock();
        for (k, v) in approvals {
            map.insert(k.clone(), v.clone());
        }
        Ok(())
    }

    async fn get_regional_activations(
        &self,
        _db_path: &Path,
        _api_base_url: &str,
        _bot_id: i64,
    ) -> BotResult<HashMap<String, String>> {
        Ok(self.regional_activations.lock().clone())
    }

    async fn save_regional_activation(
        &self,
        _db_path: &Path,
        _api_base_url: &str,
        _bot_id: i64,
        subscription_id: &str,
        fingerprint: &str,
    ) -> BotResult<()> {
        self.regional_activations
            .lock()
            .insert(subscription_id.to_string(), fingerprint.to_string());
        Ok(())
    }

    async fn enqueue_status_transition(
        &self,
        _db_path: &Path,
        transition: &BotDataApiTelegramTransition,
    ) -> BotResult<()> {
        self.status_transitions
            .lock()
            .push_back(BotDataApiStatusClaim {
                bot_id: transition.bot_id,
                telegram_user_id: transition.telegram_user_id,
                generation: 1,
                blocked: transition.blocked,
                occurred_at_utc: transition.occurred_at_utc,
                attempts: 0,
                lease_token: "lease-1".into(),
                lease_until_utc: transition.occurred_at_utc + chrono::Duration::minutes(1),
            });
        Ok(())
    }

    async fn try_claim_next_status(
        &self,
        _db_path: &Path,
        bot_id: i64,
        _now_utc: DateTime<Utc>,
    ) -> BotResult<Option<BotDataApiStatusClaim>> {
        let mut q = self.status_transitions.lock();
        if let Some(pos) = q.iter().position(|c| c.bot_id == bot_id) {
            Ok(q.remove(pos))
        } else {
            Ok(None)
        }
    }

    async fn complete_status(
        &self,
        _db_path: &Path,
        _claim: &BotDataApiStatusClaim,
    ) -> BotResult<bool> {
        Ok(true)
    }

    async fn retry_status(
        &self,
        _db_path: &Path,
        claim: &BotDataApiStatusClaim,
        _retry_after_utc: DateTime<Utc>,
        _error_classification: &str,
    ) -> BotResult<()> {
        let mut next = claim.clone();
        next.attempts += 1;
        self.status_transitions.lock().push_back(next);
        Ok(())
    }

    async fn initialize_change_feed(&self, _db_path: &Path) -> BotResult<()> {
        Ok(())
    }

    async fn get_change_cursor(
        &self,
        _db_path: &Path,
        _scope: &str,
    ) -> BotResult<Option<DataApiChangeCursor>> {
        Ok(self.change_cursor.lock().clone())
    }

    async fn save_change_page(
        &self,
        _db_path: &Path,
        _scope: &str,
        _previous: Option<&DataApiChangeCursor>,
        page: &DataApiChangePage,
    ) -> BotResult<bool> {
        *self.change_cursor.lock() = Some(page.cursor.clone());
        let mut jobs = self.change_jobs.lock();
        for r in &page.regions {
            jobs.push_back(DataApiChangeJob {
                kind: "region".into(),
                target: r.target.clone(),
                version: r.version,
                attempt: 1,
                lease_token: "lease".into(),
            });
        }
        for a in &page.addresses {
            jobs.push_back(DataApiChangeJob {
                kind: "address".into(),
                target: a.target.clone(),
                version: a.version,
                attempt: 1,
                lease_token: "lease".into(),
            });
        }
        Ok(true)
    }

    async fn claim_change(
        &self,
        _db_path: &Path,
        _scope: &str,
        kind: &str,
        _now_utc: DateTime<Utc>,
    ) -> BotResult<Option<DataApiChangeJob>> {
        let mut jobs = self.change_jobs.lock();
        if let Some(pos) = jobs.iter().position(|j| j.kind == kind) {
            Ok(jobs.remove(pos))
        } else {
            Ok(None)
        }
    }

    async fn finish_change(
        &self,
        _db_path: &Path,
        _scope: &str,
        _kind: &str,
        job: &DataApiChangeJob,
        retry_at_utc: Option<DateTime<Utc>>,
    ) -> BotResult<()> {
        if retry_at_utc.is_some() {
            let mut next = job.clone();
            next.attempt += 1;
            self.change_jobs.lock().push_back(next);
        }
        Ok(())
    }

    async fn next_change_delay(
        &self,
        _db_path: &Path,
        _scope: &str,
        _kind: &str,
        _now_utc: DateTime<Utc>,
    ) -> BotResult<Duration> {
        Ok(Duration::from_millis(50))
    }

    async fn observe_reference_schedule(
        &self,
        _db_path: &Path,
        request: ObserveReferenceScheduleRequest,
    ) -> BotResult<()> {
        let api = request.api_base_url.trim().trim_end_matches('/').to_owned();
        let b = &request.binding;
        let key = format!(
            "{}|{}|{}|{}|{}|{}|{}",
            api, b.bot_id, b.telegram_user_id, b.source_id, b.settlement, b.street, b.building
        );
        let is_reference = request.selected_line_missing
            || request
                .reference_group
                .as_deref()
                .is_some_and(|g| !g.trim().is_empty());
        let mut map = self.reference_notices.lock();
        if is_reference {
            let mut due_at = request.now_utc + chrono::Duration::days(1);
            if let Some(prev) = map.get(&key).and_then(|r| r.last_delivered_at_utc) {
                let cd = prev + request.cooldown;
                if cd > due_at {
                    due_at = cd;
                }
            }
            let mut binding = request.binding.clone();
            binding.legacy_subscription_id = "reference-notice".to_owned();
            binding.mapping_generation.clear();
            binding.last_synchronized_at_utc = DateTime::<Utc>::UNIX_EPOCH;
            binding.address_id = None;
            let notice = ReferenceScheduleNotice {
                binding,
                group_key: request.reference_group.unwrap_or_default(),
                line_id: request.selected_line_id,
                previous_line_count: request.previous_line_count,
                line_selection_needs_confirmation: request.line_selection_needs_confirmation,
                selected_line_missing: request.selected_line_missing,
            };
            map.entry(key)
                .and_modify(|row| {
                    let changed_payload = row.notice != notice;
                    let restart = !row.is_reference || row.first_unconfirmed_at_utc.is_none();
                    row.notice = notice.clone();
                    if !row.is_reference {
                        row.pending = true;
                    }
                    row.is_reference = true;
                    if restart {
                        row.next_attempt_at_utc = due_at;
                        row.first_unconfirmed_at_utc = Some(request.now_utc);
                    }
                    if changed_payload || restart {
                        row.lease_token = None;
                    }
                })
                .or_insert(MockReferenceNoticeRow {
                    api_base_url: api,
                    bot_id: request.binding.bot_id,
                    notice,
                    is_reference: true,
                    pending: true,
                    last_delivered_at_utc: None,
                    next_attempt_at_utc: due_at,
                    first_unconfirmed_at_utc: Some(request.now_utc),
                    lease_token: None,
                });
        } else if let Some(row) = map.get_mut(&key) {
            row.is_reference = false;
            row.pending = false;
            row.lease_token = None;
            row.first_unconfirmed_at_utc = None;
        }
        Ok(())
    }

    async fn claim_reference_schedule_notice(
        &self,
        _db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ReferenceScheduleNoticeClaim>> {
        let api = api_base_url.trim().trim_end_matches('/');
        let cutoff = now_utc - chrono::Duration::days(1);
        let mut map = self.reference_notices.lock();
        let chosen_key = map
            .iter()
            .filter(|(_, r)| {
                r.api_base_url == api
                    && r.bot_id == bot_id
                    && r.pending
                    && r.is_reference
                    && r.next_attempt_at_utc <= now_utc
                    && r.first_unconfirmed_at_utc.is_some_and(|t| t <= cutoff)
            })
            .min_by(|(k1, r1), (k2, r2)| {
                r1.next_attempt_at_utc
                    .cmp(&r2.next_attempt_at_utc)
                    .then_with(|| k1.cmp(k2))
            })
            .map(|(k, _)| k.clone());
        let Some(notice_key) = chosen_key else {
            return Ok(None);
        };
        let lease_id = self.lease_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let lease_token = format!("ref-lease-{lease_id}");
        if let Some(row) = map.get_mut(&notice_key) {
            row.lease_token = Some(lease_token.clone());
            row.next_attempt_at_utc = now_utc + chrono::Duration::minutes(1);
            return Ok(Some(ReferenceScheduleNoticeClaim {
                notice_key,
                lease_token,
                notice: row.notice.clone(),
            }));
        }
        Ok(None)
    }

    async fn complete_reference_schedule_notice(
        &self,
        _db_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
        now_utc: DateTime<Utc>,
        delivered: bool,
    ) -> BotResult<bool> {
        let mut map = self.reference_notices.lock();
        let Some(row) = map.get_mut(&claim.notice_key) else {
            return Ok(false);
        };
        if delivered {
            row.pending = false;
            row.lease_token = None;
            if row.last_delivered_at_utc.is_none_or(|prev| prev < now_utc) {
                row.last_delivered_at_utc = Some(now_utc);
            }
            Ok(true)
        } else if row.lease_token.as_deref() == Some(claim.lease_token.as_str())
            && row.is_reference
            && row.pending
        {
            row.next_attempt_at_utc = now_utc + chrono::Duration::minutes(10);
            row.lease_token = None;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn is_reference_schedule_notice_current(
        &self,
        _db_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
    ) -> BotResult<bool> {
        let map = self.reference_notices.lock();
        Ok(map.get(&claim.notice_key).is_some_and(|row| {
            row.lease_token.as_deref() == Some(claim.lease_token.as_str())
                && row.pending
                && row.is_reference
        }))
    }
}

/// In-memory `OperationalStoresPort`.
#[derive(Default)]
pub struct MockOperationalStoresPort {
    pub sync_queue: Mutex<VecDeque<InteractiveSyncJob>>,
    pub pending_webapp: Mutex<Vec<WebAppSubmissionRow>>,
    pub completed_webapp: Mutex<Vec<(i64, String, bool, String)>>,
    pub post_launches: Mutex<HashMap<(i64, String), PostAppearanceLaunchRow>>,
    pub editor_grants: Mutex<HashMap<String, TemplateEditorGrantRow>>,
    pub resolved_entries: Mutex<Vec<ResolvedAddressScheduleEntry>>,
    pub delivery_metrics: Mutex<Vec<ScheduleDeliveryMetric>>,
    pub delivery_rows: Mutex<HashMap<String, HashMap<String, ScheduleDeliveryRecipientSnapshot>>>,
    pub acked_reminders: Mutex<Vec<String>>,
    pub acked_house_outages: Mutex<Vec<String>>,
    pub expiries: Mutex<Vec<dtek_storage::house_outage_notifications::NoticeExpiry>>,
    pub community_forum_config: Mutex<Option<CommunityForumConfig>>,
}

#[async_trait]
impl OperationalStoresPort for MockOperationalStoresPort {
    async fn enqueue_interactive_sync(
        &self,
        _db_path: &Path,
        job: &InteractiveSyncJob,
    ) -> BotResult<InteractiveSyncEnqueueOutcome> {
        let mut q = self.sync_queue.lock();
        if q.iter().any(|j| j.dedup_key == job.dedup_key) {
            return Ok(InteractiveSyncEnqueueOutcome::AlreadyQueued);
        }
        q.push_back(job.clone());
        Ok(InteractiveSyncEnqueueOutcome::Added)
    }

    async fn recover_interactive_sync(&self, _db_path: &Path) -> BotResult<()> {
        Ok(())
    }

    async fn claim_interactive_sync(
        &self,
        _db_path: &Path,
    ) -> BotResult<Option<InteractiveSyncJob>> {
        Ok(self.sync_queue.lock().pop_front())
    }

    async fn finish_interactive_sync(
        &self,
        _db_path: &Path,
        job: &InteractiveSyncJob,
        retry: bool,
    ) -> BotResult<()> {
        if retry {
            let mut next = job.clone();
            next.attempts += 1;
            self.sync_queue.lock().push_back(next);
        }
        Ok(())
    }

    async fn observe_and_claim_reminder(
        &self,
        _db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        occurrences: &[ScheduleReminderOccurrence],
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ScheduleReminderClaim>> {
        let acked = self.acked_reminders.lock();
        for occ in occurrences {
            let key = format!("{publication_id}:{}", occ.event_key());
            if occ.due_at_utc() <= now_utc && occ.start_utc > now_utc && !acked.contains(&key) {
                return Ok(Some(ScheduleReminderClaim {
                    publication_id: publication_id.to_string(),
                    target_fingerprint: target_fingerprint.to_string(),
                    token: key,
                    occurrence: occ.clone(),
                }));
            }
        }
        Ok(None)
    }

    async fn acknowledge_reminder(
        &self,
        _db_path: &Path,
        claim: &ScheduleReminderClaim,
    ) -> BotResult<()> {
        self.acked_reminders.lock().push(claim.token.clone());
        Ok(())
    }

    async fn retry_reminder(
        &self,
        _db_path: &Path,
        _claim: &ScheduleReminderClaim,
        _retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn observe_and_claim_house_outage(
        &self,
        _db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        observation: Option<&HouseOutageObservation>,
        enabled: bool,
        _now_utc: DateTime<Utc>,
        _emergency_only: bool,
        _notify_restoration_time_changes: bool,
    ) -> BotResult<Option<HouseOutageNotificationClaim>> {
        if !enabled {
            return Ok(None);
        }
        let Some(obs) = observation else {
            return Ok(None);
        };
        let key = format!("{publication_id}:{}", obs.event_key());
        if self.acked_house_outages.lock().contains(&key) {
            return Ok(None);
        }
        Ok(Some(HouseOutageNotificationClaim {
            publication_id: publication_id.to_string(),
            target_fingerprint: target_fingerprint.to_string(),
            token: key,
            observation: obs.clone(),
            previously_delivered: None,
        }))
    }

    async fn reserve_house_outage_target(
        &self,
        _db_path: &Path,
        _claim: &HouseOutageNotificationClaim,
        now_utc: DateTime<Utc>,
    ) -> BotResult<HouseOutageTargetReservationResult> {
        Ok(HouseOutageTargetReservationResult {
            status: HouseOutageTargetReservation::Reserved,
            retry_at: now_utc,
        })
    }

    async fn acknowledge_house_outage(
        &self,
        _db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        expiry: Option<dtek_storage::house_outage_notifications::NoticeExpiry>,
    ) -> BotResult<()> {
        self.expiries.lock().extend(expiry);
        self.acked_house_outages.lock().push(claim.token.clone());
        Ok(())
    }

    async fn acknowledge_house_outage_sibling(
        &self,
        _db_path: &Path,
        claim: &HouseOutageNotificationClaim,
    ) -> BotResult<()> {
        self.acked_house_outages.lock().push(claim.token.clone());
        Ok(())
    }

    async fn retry_house_outage(
        &self,
        _db_path: &Path,
        _claim: &HouseOutageNotificationClaim,
        _retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn save_delivery_metric(
        &self,
        _db_path: &Path,
        metric: &ScheduleDeliveryMetric,
    ) -> BotResult<()> {
        self.delivery_metrics.lock().push(metric.clone());
        Ok(())
    }

    async fn save_delivery_checkpoint(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        changed: &[ScheduleDeliveryRecipientSnapshot],
    ) -> BotResult<()> {
        self.save_delivery_metric(db_path, metric).await?;
        let mut updates = self.delivery_rows.lock();
        let rows = updates.entry(metric.update_id.clone()).or_default();
        for row in changed {
            rows.insert(row.subscription_id.clone(), row.clone());
        }
        Ok(())
    }

    async fn load_recent_delivery_metrics(
        &self,
        _db_path: &Path,
        limit: usize,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>> {
        let guard = self.delivery_metrics.lock();
        Ok(guard.iter().rev().take(limit).cloned().collect())
    }

    async fn load_delivery_diagnostics(
        &self,
        _db_path: &Path,
        _source_key: &str,
        update_id: &str,
    ) -> BotResult<Vec<ScheduleDeliveryRecipientSnapshot>> {
        Ok(self
            .delivery_rows
            .lock()
            .get(update_id)
            .map(|rows| rows.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn has_active_post_appearance_launch(
        &self,
        _db_path: &Path,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        Ok(self
            .post_launches
            .lock()
            .values()
            .any(|l| !l.consumed && !l.canceled && l.expires_at_utc > now_utc))
    }

    async fn issue_post_appearance_launch(
        &self,
        _db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
        fingerprint: &str,
        expires_at_utc: DateTime<Utc>,
        message_id: Option<i32>,
    ) -> BotResult<Option<i32>> {
        let mut map = self.post_launches.lock();
        let prev = map
            .insert(
                (user_id, subscription_id.to_string()),
                PostAppearanceLaunchRow {
                    id: launch_id.to_string(),
                    user_id,
                    subscription_id: subscription_id.to_string(),
                    fingerprint: fingerprint.to_string(),
                    expires_at_utc,
                    message_id,
                    consumed: false,
                    canceled: false,
                },
            )
            .and_then(|old| old.message_id);
        Ok(prev)
    }

    async fn read_post_appearance_launch(
        &self,
        _db_path: &Path,
        user_id: i64,
        subscription_id: &str,
    ) -> BotResult<Option<PostAppearanceLaunchRow>> {
        Ok(self
            .post_launches
            .lock()
            .get(&(user_id, subscription_id.to_string()))
            .cloned())
    }

    async fn consume_post_appearance_launch(
        &self,
        _db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
    ) -> BotResult<()> {
        if let Some(row) = self
            .post_launches
            .lock()
            .get_mut(&(user_id, subscription_id.to_string()))
        {
            if row.id == launch_id {
                row.consumed = true;
            }
        }
        Ok(())
    }

    async fn cancel_owner_post_appearance_launches(
        &self,
        _db_path: &Path,
        user_id: i64,
    ) -> BotResult<Vec<i32>> {
        let mut retired = Vec::new();
        for row in self.post_launches.lock().values_mut() {
            if row.user_id == user_id && !row.consumed && !row.canceled {
                row.canceled = true;
                if let Some(mid) = row.message_id {
                    retired.push(mid);
                }
            }
        }
        Ok(retired)
    }

    async fn issue_template_editor_grant(
        &self,
        _db_path: &Path,
        owner_user_id: i64,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<String> {
        let token = format!("grant_{owner_user_id}_{subscription_id}");
        let hash = crate::fingerprints::sha256_upper(token.as_bytes());
        self.editor_grants.lock().insert(
            hash,
            TemplateEditorGrantRow {
                owner_user_id,
                subscription_id: subscription_id.to_string(),
                expires_at_utc: now_utc + chrono::Duration::hours(24),
            },
        );
        Ok(token)
    }

    async fn find_template_editor_grant_by_hash(
        &self,
        _db_path: &Path,
        token_hash: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<TemplateEditorGrantRow>> {
        Ok(self
            .editor_grants
            .lock()
            .get(&token_hash.to_ascii_uppercase())
            .filter(|g| g.expires_at_utc > now_utc)
            .cloned())
    }

    async fn read_pending_webapp_submissions(
        &self,
        _inbox_db_path: &Path,
        _now_utc: DateTime<Utc>,
        limit: usize,
    ) -> BotResult<Vec<WebAppSubmissionRow>> {
        Ok(self
            .pending_webapp
            .lock()
            .iter()
            .take(limit)
            .cloned()
            .collect())
    }

    async fn complete_webapp_submission(
        &self,
        _inbox_db_path: &Path,
        user_id: i64,
        launch_id: &str,
        success: bool,
        message: &str,
        _completed_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.pending_webapp
            .lock()
            .retain(|r| !(r.user_id == user_id && r.launch_id == launch_id));
        self.completed_webapp.lock().push((
            user_id,
            launch_id.to_string(),
            success,
            message.to_string(),
        ));
        Ok(())
    }

    async fn append_resolved_schedule(
        &self,
        _audit_db_path: &Path,
        entry: &ResolvedAddressScheduleEntry,
    ) -> BotResult<()> {
        let mut entries = self.resolved_entries.lock();
        let mut copy = entry.clone();
        if copy.entry_id == 0 {
            copy.entry_id = (entries.len() as i64) + 1;
        }
        entries.push(copy);
        Ok(())
    }

    async fn load_recent_resolved_schedules(
        &self,
        _audit_db_path: &Path,
        limit: usize,
        subscription_key: Option<&str>,
    ) -> BotResult<Vec<ResolvedAddressScheduleEntry>> {
        let entries = self.resolved_entries.lock();
        Ok(entries
            .iter()
            .rev()
            .filter(|e| subscription_key.is_none_or(|k| e.subscription_key == k))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn load_resolved_subscription_stats(
        &self,
        _audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleSubscriptionStat>> {
        Ok(Vec::new())
    }

    async fn load_resolved_address_stats(
        &self,
        _audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleAddressStat>> {
        Ok(Vec::new())
    }

    async fn prune_resolved_schedule_history_batch(
        &self,
        _audit_db_path: &Path,
        _cutoff_utc: DateTime<Utc>,
        after_entry_id: i64,
        _after_payload_hash: Option<&str>,
        _batch_size: usize,
    ) -> BotResult<RetentionPruneBatchResult> {
        Ok(RetentionPruneBatchResult {
            deleted_rows: 0,
            deleted_payloads: 0,
            next_entry_id: after_entry_id,
            next_payload_hash: None,
            reached_end: true,
            deferred: false,
            budget_exceeded: false,
        })
    }

    async fn load_community_forum_config(
        &self,
        _db_path: &Path,
    ) -> BotResult<Option<CommunityForumConfig>> {
        Ok(self.community_forum_config.lock().clone())
    }

    async fn save_community_forum_config(
        &self,
        _db_path: &Path,
        config: &CommunityForumConfig,
    ) -> BotResult<()> {
        *self.community_forum_config.lock() = Some(config.clone());
        Ok(())
    }
}

/// In-memory `AssistantPort`.
#[derive(Default)]
pub struct MockAssistantPort {
    pub transcript: Mutex<Option<String>>,
    pub voice_requests: Mutex<u32>,
    pub next_reply: Mutex<Option<AssistantAddressReply>>,
    pub next_intent_json: Mutex<Option<String>>,
    pub next_wizard_json: Mutex<Option<String>>,
    pub reset_users: Mutex<Vec<i64>>,
    pub funnel_events: Mutex<Vec<(FunnelStage, i64, String)>>,
}

#[async_trait]
impl AssistantPort for MockAssistantPort {
    fn voice_enabled(&self) -> bool {
        self.transcript.lock().is_some()
    }
    async fn transcribe_voice(&self, _: &[u8]) -> Option<String> {
        *self.voice_requests.lock() += 1;
        self.transcript.lock().clone()
    }
    async fn ask_assistant(
        &self,
        request: AssistantQueryRequest,
        _options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<AssistantAddressReply> {
        if let Some(reply) = self.next_reply.lock().clone() {
            return Ok(reply);
        }
        Ok(AssistantAddressReply {
            text: format!("Відповідь помічника на: {}", request.question),
            address: None,
            group: None,
            choices: None,
            clear_previous_actions: false,
        })
    }

    async fn route_intent(
        &self,
        _system_prompt: &str,
        _user_prompt: &str,
        _options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<Option<String>> {
        Ok(self.next_intent_json.lock().clone())
    }

    async fn parse_address_wizard(
        &self,
        _system_prompt: &str,
        _user_prompt: &str,
        _options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<Option<String>> {
        Ok(self.next_wizard_json.lock().clone())
    }

    async fn reset_conversation(
        &self,
        user_id: i64,
        _options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<()> {
        self.reset_users.lock().push(user_id);
        Ok(())
    }

    fn cancel_user_requests(&self, _user_id: i64) {}

    fn log_funnel_event(
        &self,
        stage: FunnelStage,
        user_id: i64,
        _chat_id: i64,
        funnel_id: &str,
        _action_kind: Option<&str>,
        _subscription_id: Option<&str>,
        _success: bool,
    ) {
        self.funnel_events
            .lock()
            .push((stage, user_id, funnel_id.to_string()));
    }
}

/// Complete test harness bundle exposing both concrete mocks and `BotPorts`.
pub struct MockBotHarness {
    pub telegram: Arc<MockTelegramPort>,
    pub data_api: Arc<MockDataApiPort>,
    pub collector: Arc<MockScheduleCollectorPort>,
    pub renderer: Arc<MockDayRendererPort>,
    pub state_store: Arc<MockBotStateStorePort>,
    pub data_api_store: Arc<MockDataApiStateStorePort>,
    pub ops_store: Arc<MockOperationalStoresPort>,
    pub assistant: Arc<MockAssistantPort>,
}

impl MockBotHarness {
    /// Creates a fresh harness with all ports wired to in-memory mocks.
    #[must_use]
    pub fn new() -> Self {
        Self {
            telegram: Arc::new(MockTelegramPort::default()),
            data_api: Arc::new(MockDataApiPort::default()),
            collector: Arc::new(MockScheduleCollectorPort::default()),
            renderer: Arc::new(MockDayRendererPort::default()),
            state_store: Arc::new(MockBotStateStorePort::default()),
            data_api_store: Arc::new(MockDataApiStateStorePort::default()),
            ops_store: Arc::new(MockOperationalStoresPort::default()),
            assistant: Arc::new(MockAssistantPort::default()),
        }
    }

    /// Converts this harness into a `BotPorts` dependency bundle.
    #[must_use]
    pub fn ports(&self) -> BotPorts {
        BotPorts {
            telegram: Arc::clone(&self.telegram) as Arc<dyn TelegramPort>,
            data_api: Some(Arc::clone(&self.data_api) as Arc<dyn DataApiPort>),
            collector: Arc::clone(&self.collector) as Arc<dyn ScheduleCollectorPort>,
            renderer: Arc::clone(&self.renderer) as Arc<dyn DayRendererPort>,
            state_store: Arc::clone(&self.state_store) as Arc<dyn BotStateStorePort>,
            data_api_store: Arc::clone(&self.data_api_store) as Arc<dyn DataApiStateStorePort>,
            ops_store: Arc::clone(&self.ops_store) as Arc<dyn OperationalStoresPort>,
            assistant: Arc::clone(&self.assistant) as Arc<dyn AssistantPort>,
        }
    }
}

impl Default for MockBotHarness {
    fn default() -> Self {
        Self::new()
    }
}
