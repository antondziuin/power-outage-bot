//! Async port traits decoupling `dtek-bot-logic` from concrete I/O crates
//! (`dtek-storage`, `dtek-net`, `dtek-render`, `dtek-ai`) while using `dtek-core` domain types.
//!
//! Concrete implementations live in `crate::adapters` and in-memory test doubles live in tests.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use dtek_core::config::{DtekDataApiOptions, TelegramChannelOutageBotOptions};
use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressReply, BotDataApiBinding,
    BotDataApiBindingCutoverState, BotDataApiBindingParity, BotDataApiBootstrapCheckpoint,
    BotDataApiStatusClaim, BotDataApiTelegramTransition, BotPersistentState,
    ChannelSubscriptionState, DayMessageState,
    DtekAddressLookupRequest, DtekDataApiBootstrapRequest, DtekDataApiBootstrapStatus,
    DtekDataApiBotMetadata, DtekDataApiBuildingsPage, DtekDataApiImportRequest,
    DtekDataApiImportResult, DtekDataApiRegionSchedule, DtekDataApiSettlementsPage,
    DtekDataApiStreetWatch, DtekDataApiStreetsPage, DtekDataApiSubscription,
    DtekDataApiSubscriptionCreate, DtekDataApiSubscriptionCreateResult,
    DtekDataApiSubscriptionUpdate, DtekDataApiSubscriptionsPage, DtekDataApiTelegramStatusResult,
    DtekDataApiUser, DtekDataApiUserProfile, DtekHouseCandidatesResult, DtekRegionSnapshot,
    DtekStreetCatalogResult, DtekValueCandidatesResult, HouseOutageNotificationClaim,
    HouseOutageObservation, HouseOutageTargetReservationResult, ResolvedAddressScheduleAddressStat,
    ResolvedAddressScheduleEntry, ResolvedAddressScheduleSubscriptionStat, ScheduleDeliveryMetric,
    ScheduleDeliveryRecipientSnapshot, ScheduleReminderClaim, ScheduleReminderOccurrence,
    TelegramApiResult, TelegramChatInfo, TelegramChatMemberCountInfo, TelegramChatMemberInfo,
    TelegramForumTopicInfo, TelegramMeInfo, TelegramUpdateDto,
};
use dtek_core::schedule::ScheduleDayChanges;
pub use dtek_storage::{
    CommunityForumConfig, CommunityReleaseAnnouncement, ObserveReferenceScheduleRequest,
    ReferenceScheduleNotice, ReferenceScheduleNoticeClaim,
};

use crate::error::BotResult;

/// Explicit send priority lane replacing C#'s `AsyncLocal<SendLane>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SendLane {
    /// Interactive user replies, commands, setup wizard, interactive sync notices.
    #[default]
    Interactive,
    /// Scheduled sync, fast regional fan-out, reminders, house outage notices, admin bulk refresh.
    Background,
}

/// Inline keyboard button (either callback data or WebApp / URL link).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InlineButton {
    Callback { text: String, data: String },
    WebApp { text: String, url: String },
    Url { text: String, url: String },
}

impl InlineButton {
    #[must_use]
    pub fn callback(text: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Callback {
            text: text.into(),
            data: data.into(),
        }
    }

    #[must_use]
    pub fn web_app(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self::WebApp {
            text: text.into(),
            url: url.into(),
        }
    }

    #[must_use]
    pub fn url(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self::Url {
            text: text.into(),
            url: url.into(),
        }
    }
}

/// Result of a Telegram `getUpdates` long poll.
#[derive(Debug, Clone, Default)]
pub struct TelegramPollOutcome {
    pub success: bool,
    pub updates: Vec<TelegramUpdateDto>,
    pub status_code: Option<u16>,
    pub failure_code: Option<String>,
    pub retry_after: Option<Duration>,
}

/// Options for sending a Telegram text message.
#[derive(Debug, Clone, Default)]
pub struct SendTextRequest {
    pub chat_id: String,
    pub text: String,
    pub lane: SendLane,
    pub remove_reply_keyboard: bool,
    pub reply_to_message_id: Option<i32>,
    pub message_thread_id: Option<i32>,
    pub disable_notification: bool,
}

/// Options for sending a Telegram photo message.
#[derive(Debug, Clone)]
pub struct SendPhotoRequest {
    pub chat_id: String,
    pub png_bytes: Vec<u8>,
    pub file_name: String,
    pub caption: String,
    pub lane: SendLane,
    pub message_thread_id: Option<i32>,
    pub disable_notification: bool,
    pub reply_to_message_id: Option<i32>,
}

/// Options for replacing the media & caption of an existing Telegram photo message.
#[derive(Debug, Clone)]
pub struct EditPhotoMediaRequest {
    pub chat_id: String,
    pub message_id: i32,
    pub png_bytes: Vec<u8>,
    pub file_name: String,
    pub caption: String,
    pub lane: SendLane,
}

/// Telegram Bot API transport port (`dtek-net`).
#[async_trait]
pub trait TelegramPort: Send + Sync {
    async fn download_voice(&self, _bot_token: &str, _file_id: &str) -> Option<Vec<u8>> {
        None
    }
    async fn poll_updates(
        &self,
        bot_token: &str,
        offset: i64,
        timeout_seconds: i32,
    ) -> BotResult<TelegramPollOutcome>;

    async fn set_my_commands(&self, bot_token: &str) -> BotResult<TelegramApiResult>;

    async fn get_me(&self, bot_token: &str) -> BotResult<TelegramMeInfo>;

    async fn get_chat(&self, bot_token: &str, chat_id: &str) -> BotResult<TelegramChatInfo>;

    async fn get_chat_member(
        &self,
        bot_token: &str,
        chat_id: &str,
        user_id: i64,
    ) -> BotResult<TelegramChatMemberInfo>;

    async fn get_chat_member_count(
        &self,
        bot_token: &str,
        chat_id: &str,
    ) -> BotResult<TelegramChatMemberCountInfo>;

    async fn send_text(
        &self,
        bot_token: &str,
        request: SendTextRequest,
    ) -> BotResult<TelegramApiResult>;

    async fn send_publication_text(
        &self,
        bot_token: &str,
        request: SendTextRequest,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        if !can_send() {
            return Ok(dtek_net::telegram::publication_superseded_result());
        }
        self.send_text(bot_token, request).await
    }

    async fn send_reply_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        text: &str,
        buttons: &[String],
        one_time_keyboard: bool,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn send_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        text: &str,
        rows: &[Vec<InlineButton>],
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn edit_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        message_id: i32,
        text: &str,
        rows: &[Vec<InlineButton>],
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn remove_inline_keyboard(
        &self,
        bot_token: &str,
        chat_id: i64,
        message_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn send_photo(
        &self,
        bot_token: &str,
        request: SendPhotoRequest,
    ) -> BotResult<TelegramApiResult>;

    /// A publication can be invalidated while waiting for a chat or a transport permit.
    async fn send_publication_photo(
        &self,
        bot_token: &str,
        request: SendPhotoRequest,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        if !can_send() {
            return Ok(dtek_net::telegram::publication_superseded_result());
        }
        self.send_photo(bot_token, request).await
    }

    async fn edit_photo_media(
        &self,
        bot_token: &str,
        request: EditPhotoMediaRequest,
    ) -> BotResult<TelegramApiResult>;

    async fn edit_publication_photo(
        &self,
        bot_token: &str,
        request: EditPhotoMediaRequest,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        if !can_send() {
            return Ok(dtek_net::telegram::publication_superseded_result());
        }
        self.edit_photo_media(bot_token, request).await
    }

    async fn edit_schedule_message(
        &self,
        bot_token: &str,
        edit: dtek_net::telegram::ScheduleMessageEdit<'_>,
        lane: SendLane,
        can_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> BotResult<TelegramApiResult> {
        if !can_send() {
            return Ok(dtek_net::telegram::publication_superseded_result());
        }
        self.edit_message_caption(bot_token, edit.chat_id, edit.message_id, edit.body, lane)
            .await
    }

    async fn edit_message_caption(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        caption: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn send_document(
        &self,
        bot_token: &str,
        chat_id: i64,
        bytes: Vec<u8>,
        file_name: &str,
        caption: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn delete_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn create_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        name: &str,
        icon_color: Option<i32>,
        lane: SendLane,
    ) -> BotResult<TelegramForumTopicInfo>;

    async fn close_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn reopen_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_thread_id: i32,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn close_general_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn hide_general_forum_topic(
        &self,
        bot_token: &str,
        chat_id: &str,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn pin_chat_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        message_id: i32,
        disable_notification: bool,
        lane: SendLane,
    ) -> BotResult<TelegramApiResult>;

    async fn answer_callback_query(
        &self,
        bot_token: &str,
        callback_id: &str,
        text: Option<&str>,
    ) -> BotResult<TelegramApiResult>;

    async fn send_chat_action(&self, bot_token: &str, chat_id: i64, action: &str) -> BotResult<()>;

    fn is_private_recipient_blocked(&self, bot_token: &str, user_id: i64) -> bool;

    fn restore_private_recipient_blocked(&self, bot_token: &str, user_id: i64);

    fn clear_private_recipient_blocked(&self, bot_token: &str, user_id: i64);

    fn drain_newly_blocked_recipients(&self) -> Vec<(i64, DateTime<Utc>)>;
}

/// Cursor returned by the Data API `/telegram/changes` long-poll feed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DataApiChangeCursor {
    pub epoch: String,
    pub regional: i64,
    pub address: i64,
}

/// Single queued change-feed hint (regional snapshot or personal address update).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataApiChangeHint {
    pub target: String,
    pub version: i64,
    pub observed_at: Option<DateTime<Utc>>,
}

/// Page returned from Data API `/telegram/changes`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DataApiChangePage {
    pub cursor: DataApiChangeCursor,
    pub reset: bool,
    pub regions: Vec<DataApiChangeHint>,
    pub addresses: Vec<DataApiChangeHint>,
}

/// Durable change-feed dispatch job claimed from SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangeJob {
    pub kind: String,
    pub target: String,
    pub version: i64,
    pub attempt: i32,
    pub lease_token: String,
}

/// Central DTEK Data API HTTP client port (`dtek-net`).
#[async_trait]
pub trait DataApiPort: Send + Sync {
    async fn get_bot_metadata(&self) -> BotResult<DtekDataApiBotMetadata>;

    async fn get_bootstrap(&self) -> BotResult<DtekDataApiBootstrapStatus>;

    async fn submit_bootstrap(
        &self,
        request: &DtekDataApiBootstrapRequest,
    ) -> BotResult<DtekDataApiBootstrapStatus>;

    async fn get_user(&self, telegram_id: i64) -> BotResult<DtekDataApiUser>;

    async fn ensure_user(
        &self,
        telegram_id: i64,
        profile: Option<&DtekDataApiUserProfile>,
    ) -> BotResult<DtekDataApiUser>;

    async fn get_subscriptions(
        &self,
        telegram_id: i64,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSubscriptionsPage>;

    async fn get_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription>;

    /// Required immediately before committing an address-specific notification.
    async fn get_subscription_fresh(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription> {
        self.get_subscription(telegram_id, subscription_id).await
    }

    async fn create_subscription(
        &self,
        telegram_id: i64,
        request: &DtekDataApiSubscriptionCreate,
    ) -> BotResult<DtekDataApiSubscriptionCreateResult>;

    async fn update_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        request: &DtekDataApiSubscriptionUpdate,
    ) -> BotResult<DtekDataApiSubscription>;

    async fn delete_subscription(&self, telegram_id: i64, subscription_id: i64) -> BotResult<()>;

    async fn import_subscriptions(
        &self,
        telegram_id: i64,
        request: &DtekDataApiImportRequest,
    ) -> BotResult<DtekDataApiImportResult>;

    async fn report_telegram_status(
        &self,
        telegram_id: i64,
        blocked: bool,
    ) -> BotResult<DtekDataApiTelegramStatusResult>;

    /// Read the building before the user confirms a new address. A preview
    /// must never create a shared subscription or consume an address slot.
    async fn get_setup_address_state(
        &self,
        _source_id: &str,
        _settlement: &str,
        _street: &str,
        _building: &str,
    ) -> BotResult<Option<DtekDataApiSubscription>> {
        Ok(None)
    }

    async fn get_region(&self, source_id: &str) -> BotResult<DtekDataApiRegionSchedule>;

    async fn get_settlements(
        &self,
        source_id: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSettlementsPage>;

    async fn get_streets(
        &self,
        source_id: &str,
        settlement: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiStreetsPage>;

    async fn get_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiBuildingsPage>;

    async fn create_street_watch(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> BotResult<DtekDataApiStreetWatch>;

    async fn get_telegram_changes(
        &self,
        cursor: Option<&DataApiChangeCursor>,
    ) -> BotResult<DataApiChangePage>;

    /// Drops any short-TTL in-memory cached region schedule for `source_id`
    /// (called on change-feed hints and explicit regional probes).
    fn invalidate_region_cache(&self, _source_id: &str) {}

    /// Drops cached per-user subscription entries for `telegram_id` (or a single
    /// `subscription_id` when specified).
    fn invalidate_subscription_cache(&self, _telegram_id: i64, _subscription_id: Option<i64>) {}

    /// Drops cached per-user subscription entries matching `address_id` (and any
    /// entry without an `address_id`) on address-level change-feed hints.
    fn invalidate_subscription_cache_by_address(&self, _address_id: &str) {}

    /// Clears all short-TTL in-memory Data API read caches (e.g. on change-feed reset).
    fn invalidate_all_caches(&self) {}
}

/// Pluggable schedule & address collector port (Mykolaiv REST API + future direct hook, ADR-002).
#[async_trait]
pub trait ScheduleCollectorPort: Send + Sync {
    async fn warm_up(
        &self,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<()>;

    #[expect(
        clippy::too_many_arguments,
        reason = "Matches C# service port method signature directly"
    )]
    async fn fetch_region_snapshot(
        &self,
        region_id: &str,
        source_url: &str,
        affiliation: Option<&str>,
        include_city: bool,
        address_lookups: &[DtekAddressLookupRequest],
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekRegionSnapshot>;

    async fn fetch_cities(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekValueCandidatesResult>;

    async fn fetch_streets(
        &self,
        region_id: &str,
        source_url: &str,
        city: Option<&str>,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekStreetCatalogResult>;

    async fn fetch_houses(
        &self,
        region_id: &str,
        source_url: &str,
        city: Option<&str>,
        street: &str,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<DtekHouseCandidatesResult>;
}

/// Schedule PNG renderer port (`dtek-render` `chrome-headless-shell` CDP only, ADR-003).
#[async_trait]
pub trait DayRendererPort: Send + Sync {
    async fn render_status(
        &self,
        _html: String,
        _options: &TelegramChannelOutageBotOptions,
        _base: &Path,
    ) -> BotResult<Vec<u8>> {
        Err(crate::error::BotLogicError::Render(
            "No status renderer".into(),
        ))
    }

    /// None lets a text-only renderer fall back to a caption correction.
    async fn render_withdrawal(
        &self,
        _day: chrono::NaiveDate,
        _options: &TelegramChannelOutageBotOptions,
        _base: &Path,
    ) -> BotResult<Option<Vec<u8>>> {
        Ok(None)
    }

    async fn warm_up(
        &self,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<()>;

    #[expect(
        clippy::too_many_arguments,
        reason = "Matches C# service port method signature directly"
    )]
    async fn render_personal(
        &self,
        schedule_json: &str,
        group_key: &str,
        day_epoch: i64,
        address_label: &str,
        subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<Vec<u8>>;

    async fn render_all_groups(
        &self,
        schedule_json: &str,
        day_epoch: i64,
        subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<Vec<u8>>;

    fn validate_custom_html(&self, html: &str) -> Result<String, String>;

    fn image_template_identity(&self, subscription: &ChannelSubscriptionState) -> String;
}

/// Interactive sync queue job (`InteractiveSyncQueueStore`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractiveSyncJob {
    pub id: i64,
    pub dedup_key: String,
    pub owner_user_id: i64,
    pub reply_chat_id: i64,
    pub subscription_id: Option<String>,
    pub target_fingerprint: Option<String>,
    pub initial_publication: bool,
    pub kind: String,
    pub previous_group_key: Option<String>,
    pub attempts: i32,
}

/// Enqueue outcome for interactive sync requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractiveSyncEnqueueOutcome {
    Added,
    AlreadyQueued,
    QueueFull,
}

/// Pending WebApp submission row read from `webapp-inbox/webapp-submissions.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebAppSubmissionRow {
    pub user_id: i64,
    pub launch_id: String,
    pub scope: String,
    pub subscription_id: String,
    pub payload_json: String,
    pub expires_at_utc: DateTime<Utc>,
}

/// Persisted post-appearance launch capability row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostAppearanceLaunchRow {
    pub id: String,
    pub user_id: i64,
    pub subscription_id: String,
    pub fingerprint: String,
    pub expires_at_utc: DateTime<Utc>,
    pub message_id: Option<i32>,
    pub consumed: bool,
    pub canceled: bool,
}

/// Persisted template-editor grant row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateEditorGrantRow {
    pub owner_user_id: i64,
    pub subscription_id: String,
    pub expires_at_utc: DateTime<Utc>,
}

/// Result of one time-bounded resolved-schedule retention pruning batch.
#[derive(Debug, Clone, Default)]
pub struct RetentionPruneBatchResult {
    pub deleted_rows: usize,
    pub deleted_payloads: usize,
    pub next_entry_id: i64,
    pub next_payload_hash: Option<String>,
    pub reached_end: bool,
    pub deferred: bool,
    pub budget_exceeded: bool,
}

/// Primary bot state SQLite store port (`telegram-channel-outage-bot-state.db`).
#[async_trait]
pub trait BotStateStorePort: Send + Sync {
    async fn try_load_state(&self, db_path: &Path) -> BotResult<Option<BotPersistentState>>;

    async fn save_state(&self, db_path: &Path, state: &BotPersistentState) -> BotResult<()>;

    async fn save_polling_cursor(
        &self,
        db_path: &Path,
        last_update_id: i64,
        stream_version: i32,
        finished_ahead_ids: &[i64],
    ) -> BotResult<()>;

    async fn save_publication_state(
        &self,
        db_path: &Path,
        state: &BotPersistentState,
        binding: Option<&BotDataApiBinding>,
    ) -> BotResult<Option<BotDataApiBinding>>;

    async fn save_publication_day(
        &self,
        db_path: &Path,
        subscription_id: &str,
        day_key: &str,
        day_state: &DayMessageState,
    ) -> BotResult<()>;

    async fn delete_publication_day(
        &self,
        _db_path: &Path,
        _subscription_id: &str,
        _day_key: &str,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn has_accepted_webapp_submission(
        &self,
        db_path: &Path,
        user_id: i64,
        launch_id: &str,
        payload_hash: &str,
    ) -> BotResult<bool>;

    async fn try_mark_assistant_first_delivery(
        &self,
        db_path: &Path,
        subscription_id: &str,
        funnel_id: &str,
        accepted_at_utc: DateTime<Utc>,
    ) -> BotResult<bool>;
}

/// Local Data API state SQLite store port (`BotDataApiStateStore`).
#[async_trait]
pub trait DataApiStateStorePort: Send + Sync {
    async fn get_bootstrap(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<Option<BotDataApiBootstrapCheckpoint>>;

    async fn save_bootstrap(
        &self,
        db_path: &Path,
        checkpoint: &BotDataApiBootstrapCheckpoint,
    ) -> BotResult<()>;

    async fn discard_rejected_bootstrap(
        &self,
        _db_path: &Path,
        _expected: &BotDataApiBootstrapCheckpoint,
    ) -> BotResult<bool> {
        Ok(false)
    }

    async fn complete_bootstrap_registration(
        &self,
        db_path: &Path,
        expected: &BotDataApiBootstrapCheckpoint,
        bindings: &[BotDataApiBinding],
        now_utc: DateTime<Utc>,
    ) -> BotResult<BotDataApiBootstrapCheckpoint> {
        if !bindings.is_empty() {
            self.save_bindings(db_path, bindings).await?;
        }
        let mut updated = expected.clone();
        updated.phase = dtek_core::models::BotDataApiBootstrapPhase::Registered;
        updated.registered_at_utc = Some(now_utc);
        self.save_bootstrap(db_path, &updated).await?;
        Ok(updated)
    }

    async fn get_bindings(
        &self,
        db_path: &Path,
        bot_id: i64,
    ) -> BotResult<HashMap<String, BotDataApiBinding>>;

    async fn save_bindings(&self, db_path: &Path, bindings: &[BotDataApiBinding]) -> BotResult<()>;

    async fn backfill_binding_address_id(
        &self,
        _db_path: &Path,
        _bot_id: i64,
        _legacy_subscription_id: &str,
        _address_id: &str,
    ) -> BotResult<bool> {
        Ok(false)
    }

    async fn get_binding_cutovers(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<Vec<BotDataApiBindingCutoverState>>;

    #[expect(
        clippy::too_many_arguments,
        reason = "Matches C# service port method signature directly"
    )]
    async fn save_binding_readiness(
        &self,
        db_path: &Path,
        api_base_url: &str,
        binding: &BotDataApiBinding,
        configuration_fingerprint: &str,
        ready: bool,
        reason: &str,
        parity: &BotDataApiBindingParity,
        checked_at_utc: DateTime<Utc>,
    ) -> BotResult<bool>;

    async fn activate_binding(
        &self,
        db_path: &Path,
        checkpoint: &BotDataApiBootstrapCheckpoint,
        binding: &BotDataApiBinding,
        configuration_fingerprint: &str,
        activated_at_utc: DateTime<Utc>,
    ) -> BotResult<Option<BotDataApiBindingCutoverState>>;

    async fn get_operator_approvals(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<HashMap<String, String>>;

    async fn save_operator_approvals(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        approvals: &HashMap<String, String>,
    ) -> BotResult<()>;

    async fn get_regional_activations(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<HashMap<String, String>>;

    async fn save_regional_activation(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        subscription_id: &str,
        fingerprint: &str,
    ) -> BotResult<()>;

    async fn enqueue_status_transition(
        &self,
        db_path: &Path,
        transition: &BotDataApiTelegramTransition,
    ) -> BotResult<()>;

    async fn try_claim_next_status(
        &self,
        db_path: &Path,
        bot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<BotDataApiStatusClaim>>;

    async fn complete_status(
        &self,
        db_path: &Path,
        claim: &BotDataApiStatusClaim,
    ) -> BotResult<bool>;

    async fn retry_status(
        &self,
        db_path: &Path,
        claim: &BotDataApiStatusClaim,
        retry_after_utc: DateTime<Utc>,
        error_classification: &str,
    ) -> BotResult<()>;

    async fn initialize_change_feed(&self, db_path: &Path) -> BotResult<()>;

    async fn get_change_cursor(
        &self,
        db_path: &Path,
        scope: &str,
    ) -> BotResult<Option<DataApiChangeCursor>>;

    async fn save_change_page(
        &self,
        db_path: &Path,
        scope: &str,
        previous: Option<&DataApiChangeCursor>,
        page: &DataApiChangePage,
    ) -> BotResult<bool>;

    async fn record_change_fault(
        &self,
        _db_path: &Path,
        _scope: &str,
        _job: Option<&DataApiChangeJob>,
        _active: bool,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn claim_change(
        &self,
        db_path: &Path,
        scope: &str,
        kind: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<DataApiChangeJob>>;

    async fn finish_change(
        &self,
        db_path: &Path,
        scope: &str,
        kind: &str,
        job: &DataApiChangeJob,
        retry_at_utc: Option<DateTime<Utc>>,
    ) -> BotResult<()>;

    async fn next_change_delay(
        &self,
        db_path: &Path,
        scope: &str,
        kind: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Duration>;

    async fn observe_reference_schedule(
        &self,
        db_path: &Path,
        request: ObserveReferenceScheduleRequest,
    ) -> BotResult<()>;

    async fn claim_reference_schedule_notice(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ReferenceScheduleNoticeClaim>>;

    async fn complete_reference_schedule_notice(
        &self,
        db_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
        now_utc: DateTime<Utc>,
        delivered: bool,
    ) -> BotResult<bool>;

    async fn is_reference_schedule_notice_current(
        &self,
        db_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
    ) -> BotResult<bool>;
}

/// Operational SQLite stores port (queues, reminders, house outages, metrics, launches, grants,
/// WebApp inbox, and resolved-schedule audit DB).
#[async_trait]
pub trait OperationalStoresPort: Send + Sync {
    /// SQLite-backed in production. In-memory workers keep cooldowns local.
    fn chat_cooldown_store(
        &self,
        _db_path: &Path,
        _bot_id: i64,
    ) -> Option<dtek_storage::telegram_cooldowns::ChatCooldownStore> {
        None
    }

    /// Aggregate metadata only. Unavailable diagnostics must not imply an empty queue.
    async fn queue_notice(
        &self,
        _path: &Path,
        _scope: &str,
        _recipient: &str,
        _at: DateTime<Utc>,
        _rejected: Option<dtek_storage::queue_alerts::Notice>,
    ) -> BotResult<Option<dtek_storage::queue_alerts::Notice>> {
        Ok(None)
    }

    async fn record_setup_progress(
        &self,
        _path: &Path,
        _id: &str,
        _stage: dtek_storage::setup_attempts::Progress,
        _at: DateTime<Utc>,
    ) -> BotResult<()> {
        Ok(())
    }

    async fn queue_health(
        &self,
        _path: &Path,
        _now: DateTime<Utc>,
    ) -> BotResult<Option<QueueHealth>> {
        Ok(None)
    }

    // ── Interactive Sync Queue ──
    async fn enqueue_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
    ) -> BotResult<InteractiveSyncEnqueueOutcome>;

    async fn recover_interactive_sync(&self, db_path: &Path) -> BotResult<()>;

    async fn claim_interactive_sync(&self, db_path: &Path)
        -> BotResult<Option<InteractiveSyncJob>>;

    async fn finish_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
        retry: bool,
    ) -> BotResult<()>;

    // ── Schedule Reminders ──
    async fn observe_and_claim_reminder(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        occurrences: &[ScheduleReminderOccurrence],
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ScheduleReminderClaim>>;

    /// Promote a checked claim to the longer uncertain-delivery window.
    async fn mark_reminder_sending(
        &self,
        _db_path: &Path,
        _claim: &ScheduleReminderClaim,
        _now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        Ok(true)
    }

    async fn acknowledge_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
    ) -> BotResult<()>;

    async fn retry_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()>;

    // ── House Outage Notifications ──
    async fn due_house_outages(
        &self,
        _db_path: &Path,
        _now: DateTime<Utc>,
    ) -> BotResult<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Matches C# service port method signature directly"
    )]
    async fn observe_and_claim_house_outage(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        observation: Option<&HouseOutageObservation>,
        enabled: bool,
        now_utc: DateTime<Utc>,
        emergency_only: bool,
        notify_restoration_time_changes: bool,
    ) -> BotResult<Option<HouseOutageNotificationClaim>>;

    async fn reserve_house_outage_target(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        now_utc: DateTime<Utc>,
    ) -> BotResult<HouseOutageTargetReservationResult>;

    fn notice_expiry_store(
        &self,
    ) -> Option<&dtek_storage::house_outage_notifications::HouseOutageNotificationStore> {
        None
    }

    async fn acknowledge_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        expiry: Option<dtek_storage::house_outage_notifications::NoticeExpiry>,
    ) -> BotResult<()>;

    async fn acknowledge_house_outage_sibling(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
    ) -> BotResult<()>;

    async fn retry_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()>;

    // ── Delivery Metrics & Diagnostics ──
    async fn save_delivery_pass(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        changed: &[ScheduleDeliveryRecipientSnapshot],
        _fingerprint: &str,
    ) -> BotResult<()> {
        self.save_delivery_checkpoint(db_path, metric, changed)
            .await
    }

    async fn load_delivery_recovery(
        &self,
        _db_path: &Path,
        _source: &str,
    ) -> BotResult<Option<dtek_core::models::DeliveryRecovery>> {
        Ok(None)
    }

    async fn load_delivery_overview(
        &self,
        db_path: &Path,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>> {
        self.load_recent_delivery_metrics(db_path, usize::MAX).await
    }

    async fn load_delivery_history(
        &self,
        db_path: &Path,
        source: &str,
        page: usize,
        size: usize,
    ) -> BotResult<dtek_core::models::DeliveryHistoryPage> {
        let mut rows = self
            .load_recent_delivery_metrics(db_path, usize::MAX)
            .await?;
        rows.retain(|m| m.source_key == source);
        let total = rows.len();
        let offset = dtek_core::models::delivery_page_offset(total, page, size);
        Ok(dtek_core::models::DeliveryHistoryPage {
            total,
            rows: rows.into_iter().skip(offset).take(size).collect(),
        })
    }

    async fn load_delivery_update(
        &self,
        db_path: &Path,
        id: &str,
    ) -> BotResult<Option<(ScheduleDeliveryMetric, usize)>> {
        let history = self
            .load_recent_delivery_metrics(db_path, usize::MAX)
            .await?;
        Ok(history.iter().find(|m| m.update_id == id).map(|m| {
            let pos = history
                .iter()
                .take_while(|other| other.update_id != id)
                .filter(|other| other.source_key == m.source_key)
                .count();
            (m.clone(), pos)
        }))
    }

    async fn load_delivery_page(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        all: bool,
        page: usize,
        size: usize,
    ) -> BotResult<dtek_core::models::DeliveryRecipientsPage> {
        let rows = self
            .load_delivery_diagnostics(db_path, &metric.source_key, &metric.update_id)
            .await?;
        Ok(dtek_core::models::DeliveryRecipientsPage::paged(
            rows,
            metric.detected_at_utc,
            all,
            page,
            size,
        ))
    }

    async fn save_delivery_metric(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
    ) -> BotResult<()>;

    /// Persist a pass and its recipient deltas together. Summary-only ports remain usable.
    async fn save_delivery_checkpoint(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        _changed: &[ScheduleDeliveryRecipientSnapshot],
    ) -> BotResult<()> {
        self.save_delivery_metric(db_path, metric).await
    }

    async fn load_recent_delivery_metrics(
        &self,
        db_path: &Path,
        limit: usize,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>>;

    async fn load_delivery_diagnostics(
        &self,
        db_path: &Path,
        source_key: &str,
        update_id: &str,
    ) -> BotResult<Vec<ScheduleDeliveryRecipientSnapshot>>;

    // ── Post Appearance Launches & Template Editor Grants ──
    async fn has_active_post_appearance_launch(
        &self,
        db_path: &Path,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool>;

    #[expect(
        clippy::too_many_arguments,
        reason = "Matches C# service port method signature directly"
    )]
    async fn issue_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
        fingerprint: &str,
        expires_at_utc: DateTime<Utc>,
        message_id: Option<i32>,
    ) -> BotResult<Option<i32>>;

    async fn read_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
    ) -> BotResult<Option<PostAppearanceLaunchRow>>;

    async fn consume_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
    ) -> BotResult<()>;

    async fn cancel_owner_post_appearance_launches(
        &self,
        db_path: &Path,
        user_id: i64,
    ) -> BotResult<Vec<i32>>;

    async fn issue_template_editor_grant(
        &self,
        db_path: &Path,
        owner_user_id: i64,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<String>;

    async fn find_template_editor_grant_by_hash(
        &self,
        db_path: &Path,
        token_hash: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<TemplateEditorGrantRow>>;

    // ── WebApp Submissions Inbox ──
    async fn read_pending_webapp_submissions(
        &self,
        inbox_db_path: &Path,
        now_utc: DateTime<Utc>,
        limit: usize,
    ) -> BotResult<Vec<WebAppSubmissionRow>>;

    async fn complete_webapp_submission(
        &self,
        inbox_db_path: &Path,
        user_id: i64,
        launch_id: &str,
        success: bool,
        message: &str,
        completed_at_utc: DateTime<Utc>,
    ) -> BotResult<()>;

    // ── Resolved Address Schedules Audit DB ──
    async fn append_resolved_schedule(
        &self,
        audit_db_path: &Path,
        entry: &ResolvedAddressScheduleEntry,
    ) -> BotResult<()>;

    async fn load_recent_resolved_schedules(
        &self,
        audit_db_path: &Path,
        limit: usize,
        subscription_key: Option<&str>,
    ) -> BotResult<Vec<ResolvedAddressScheduleEntry>>;

    async fn load_resolved_subscription_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleSubscriptionStat>>;

    async fn load_resolved_address_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleAddressStat>>;

    async fn prune_resolved_schedule_history_batch(
        &self,
        audit_db_path: &Path,
        cutoff_utc: DateTime<Utc>,
        after_entry_id: i64,
        after_payload_hash: Option<&str>,
        batch_size: usize,
    ) -> BotResult<RetentionPruneBatchResult>;

    // ── Community Forum Config ──
    async fn load_community_forum_config(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<CommunityForumConfig>>;

    async fn save_community_forum_config(
        &self,
        db_path: &Path,
        config: &CommunityForumConfig,
    ) -> BotResult<()>;
}

/// Request sent to the AI assistant (`PowerMcpAssistantClient` + `OpenAiApiClient`).
#[derive(Debug, Clone)]
pub struct AssistantQueryRequest {
    pub user_id: i64,
    pub chat_id: i64,
    pub question: String,
    pub is_admin: bool,
    pub include_all_users_context: bool,
    pub subscriptions_summary: String,
    /// Owned, enabled addresses for private lookup disambiguation only.
    pub address_hints: Vec<AssistantAddressCandidate>,
    pub group_hints: Vec<dtek_core::models::AssistantGroupCandidate>,
    pub chosen_address: Option<AssistantAddressCandidate>,
}

/// Funnel telemetry stage logged to `AssistantConversationJournal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunnelStage {
    ReplyDelivered,
    ActionsShown,
    ActionClicked,
    SetupSaved,
    FirstDelivery,
}

/// AI assistant & OpenAI routing/wizard port (`dtek-ai`).
#[async_trait]
pub trait AssistantPort: Send + Sync {
    fn voice_enabled(&self) -> bool {
        false
    }
    async fn transcribe_voice(&self, _audio: &[u8]) -> Option<String> {
        None
    }
    async fn ask_assistant(
        &self,
        request: AssistantQueryRequest,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<AssistantAddressReply>;

    async fn route_intent(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<Option<String>>;

    async fn parse_address_wizard(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<Option<String>>;

    async fn reset_conversation(
        &self,
        user_id: i64,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<()>;

    fn cancel_user_requests(&self, user_id: i64);

    #[expect(
        clippy::too_many_arguments,
        reason = "Matches C# service port method signature directly"
    )]
    fn log_funnel_event(
        &self,
        stage: FunnelStage,
        user_id: i64,
        chat_id: i64,
        funnel_id: &str,
        action_kind: Option<&str>,
        subscription_id: Option<&str>,
        success: bool,
    );
}

/// Snapshot of runtime configuration (supports reloadable options via `watch` or `RwLock`).
#[derive(Debug, Clone, Default)]
pub struct BotRuntimeConfig {
    pub bot: TelegramChannelOutageBotOptions,
    pub data_api: DtekDataApiOptions,
    pub base_directory: std::path::PathBuf,
}

impl BotRuntimeConfig {
    /// Resolves the effective data directory (`DataDirectory` or `base_directory`).
    #[must_use]
    pub fn resolved_data_dir(&self) -> std::path::PathBuf {
        let trimmed = self.bot.data_directory.trim();
        if trimmed.is_empty() {
            self.base_directory.clone()
        } else {
            std::path::PathBuf::from(trimmed)
        }
    }

    /// Resolves the SQLite state database path.
    #[must_use]
    pub fn state_db_path(&self) -> std::path::PathBuf {
        let file = self.bot.state_database_file_name.trim();
        let name = if file.is_empty() {
            "telegram-channel-outage-bot-state.db"
        } else {
            file
        };
        self.resolved_data_dir().join(name)
    }

    /// Resolves the SQLite resolved-schedules audit database path.
    #[must_use]
    pub fn resolved_schedules_db_path(&self) -> std::path::PathBuf {
        let file = self.bot.resolved_address_schedule_database_file_name.trim();
        let name = if file.is_empty() {
            "telegram-channel-outage-bot-resolved-schedules.db"
        } else {
            file
        };
        self.resolved_data_dir().join(name)
    }

    /// Resolves the WebApp submissions inbox database path (`webapp-inbox/webapp-submissions.db`).
    #[must_use]
    pub fn webapp_inbox_db_path(&self) -> std::path::PathBuf {
        self.resolved_data_dir()
            .join("webapp-inbox")
            .join("webapp-submissions.db")
    }

    /// Resolves the legacy JSON state file path (`telegram-channel-outage-bot-state.json`).
    #[must_use]
    pub fn legacy_state_json_path(&self) -> std::path::PathBuf {
        let file = self.bot.state_file_name.trim();
        let name = if file.is_empty() {
            "telegram-channel-outage-bot-state.json"
        } else {
            file
        };
        self.resolved_data_dir().join(name)
    }

    /// Returns `true` if `user_id` is listed in `AdminUserIds`.
    #[must_use]
    pub fn is_admin(&self, user_id: i64) -> bool {
        user_id != 0 && self.bot.admin_user_ids.contains(&user_id)
    }

    /// Returns `true` if `region_id` requires selecting a city/settlement before street.
    #[must_use]
    pub fn requires_city(&self, region_id: &str) -> bool {
        !self
            .bot
            .regions_without_city
            .iter()
            .any(|r| r.eq_ignore_ascii_case(region_id.trim()))
    }

    /// Returns `true` if Data API is enabled with a non-empty base URL & service token.
    #[must_use]
    pub fn data_api_configured(&self) -> bool {
        self.data_api.enabled
            && !self.data_api.base_url.trim().is_empty()
            && !self.data_api.service_token.trim().is_empty()
    }

    /// Resolves `TimeZoneId` to `chrono_tz::Tz`, defaulting to `Europe/Kyiv`.
    #[must_use]
    pub fn time_zone(&self) -> chrono_tz::Tz {
        dtek_core::time::resolve_timezone_or_kyiv(&self.bot.time_zone_id)
    }

    /// Resolves display name for a region ID using `RegionAffiliations` or `OE_OUTAGE_REGIONS`.
    #[must_use]
    pub fn region_display_name(&self, region_id: &str) -> String {
        if let Some((_, name)) = self
            .bot
            .region_affiliations
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
        {
            if !name.trim().is_empty() {
                return name.trim().to_string();
            }
        }
        if let Some(oe) = dtek_core::regions::try_get_oe_region(Some(region_id)) {
            return oe.display_name.to_string();
        }
        match region_id.trim().to_ascii_lowercase().as_str() {
            "kyiv" | "k" => "м. Київ".to_string(),
            "kyiv_obl" => "Київська область".to_string(),
            "dnipro" => "Дніпропетровська область".to_string(),
            "odesa" => "Одеська область".to_string(),
            "donetsk" => "Донецька область".to_string(),
            "mykolaiv_obl" => "Миколаївська область".to_string(),
            other => other.to_string(),
        }
    }

    /// Returns ordered `(region_id, display_name)` pairs configured in `RegionSources`.
    #[must_use]
    pub fn ordered_regions(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .bot
            .region_sources
            .keys()
            .map(|id| (id.clone(), self.region_display_name(id)))
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        out
    }
}

/// Complete dependency bundle passed to `BotEngine` and all subsystem handlers.
#[derive(Clone)]
pub struct BotPorts {
    pub telegram: Arc<dyn TelegramPort>,
    pub data_api: Option<Arc<dyn DataApiPort>>,
    pub collector: Arc<dyn ScheduleCollectorPort>,
    pub renderer: Arc<dyn DayRendererPort>,
    pub state_store: Arc<dyn BotStateStorePort>,
    pub data_api_store: Arc<dyn DataApiStateStorePort>,
    pub ops_store: Arc<dyn OperationalStoresPort>,
    pub assistant: Arc<dyn AssistantPort>,
}

/// Convenience alias for `BTreeMap` of day messages.
pub type DayMessagesMap = BTreeMap<String, DayMessageState>;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct QueueHealth {
    pub setup: Option<dtek_storage::setup_attempts::SetupTotals>,
    pub pending: i64,
    pub max_attempts: i64,
    /// Claims beyond the first for each change still in the inbox.
    pub retry_attempts: i64,
    pub oldest_ready_secs: i64,
    pub lost_access: i64,
    pub overdue_house: i64,
    /// Pending address notices waiting for a future retry, excluding in-flight claims.
    pub deferred_house: i64,
}
