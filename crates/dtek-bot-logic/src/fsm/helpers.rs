//! Shared FSM helpers, safe `RefCell` state persistence, Telegram UI wrappers,
//! channel validation, subscription matching, and WebApp launch URL builders.

use std::cell::RefCell;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Utc};
use chrono_tz::Tz;
use serde_json::Value;
use url::Url;

use dtek_core::auth::TelegramWebAppLaunchToken;
use dtek_core::comparers::{ordinal_ignore_case_cmp, ordinal_ignore_case_eq};
use dtek_core::models::{
    BotDataApiBinding, ChannelSubscriptionState, DayMessageState, DtekAddressLookupDisposition,
    DtekAddressLookupResult, DtekDataApiSubscription, PostAppearanceSettings, SetupSessionState,
    TelegramApiResult, TelegramChatDto, TelegramMessageDto,
};
use dtek_core::regions::{is_oe_region, source_id_for_region, supports_address_collection};
use dtek_core::schedule::PublishDeduplicationHelper;
use dtek_core::text::{normalize_compact_search_text, normalize_search_text};
use dtek_core::time::format_iso8601_o;

use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::{
    data_api_settlement, interactive_sync_target_fingerprint, manage_configuration_fingerprint,
};
use crate::labels::{
    button_text_length, clean_button_text, fit_address_button_label, fit_button_label,
    BUTTON_LABEL_MAX_LENGTH,
};
use crate::outage_text::{
    build_group_only_address_label, build_manual_group_label, try_extract_group_number,
};
use crate::parsing::{
    build_chat_lookup_candidates, sanitize_file_name_part, sanitize_for_telegram_html,
    ALL_GROUPS_GROUP_TEXT,
};
use crate::ports::{
    BotPorts, BotRuntimeConfig, InlineButton, InteractiveSyncEnqueueOutcome, InteractiveSyncJob,
    SendLane, SendTextRequest,
};
use crate::state::{is_blocked_user_telegram_failure, BotRuntimeState};

// ── Shared FSM Constants ─────────────────────────────────────────────────────

pub const SUGGESTION_LIMIT: usize = 10;
pub const MIN_ADDRESS_SEARCH_LENGTH: usize = 2;
pub const HOUSE_PAGE_SIZE: usize = 25;
pub const HOUSE_BUTTONS_PER_ROW: usize = 5;
pub const MANAGE_LIST_PAGE_SIZE: usize = 8;
pub const SHARED_MANAGE_PAGE_SIZE: usize = 6;
pub const PUBLICATION_HINT_MAX_LENGTH: usize = 12;
pub const DAILY_HISTORY_SUMMARY_MAX_LENGTH: usize = 280;
pub const DAILY_HISTORY_PAGE_INFO_RESERVE_LENGTH: usize = 140;
pub const TELEGRAM_TEXT_SAFE_MAX_LENGTH: usize = 3900;

pub const TEMPLATE_EDITOR_SYNC_KIND: &str = "template";
pub const TEMPLATE_EDITOR_QUIET_REFRESH_KIND: &str = "template_quiet";
pub use dtek_storage::template_editor_grants::TEMPLATE_EDITOR_SUBMISSION_SCOPE;

pub const OBSOLETE_WEBAPP_FORM_NOTICE: &str =
    "Ця форма вже неактуальна. Відкрийте потрібну дію в боті ще раз.";
pub const EXPIRED_TEMPLATE_EDITOR_NOTICE: &str =
    "Посилання на редактор застаріло. Відкрийте редактор із меню «Вигляд поста» в боті ще раз.";
pub const LOCAL_PUBLICATION_NOTICE: &str =
    "Тут налаштовуються канали, групи та окремі сповіщення в чаті.";

/// Resolved line entry for a multi-line address during setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupAddressLine {
    pub id: String,
    pub label: String,
    pub group_key: String,
    pub group_label: String,
}

/// Result of validating access to a Telegram channel/group/private chat.
#[derive(Debug, Clone, Default)]
pub struct ChannelValidationResult {
    pub success: bool,
    pub chat_id: Option<String>,
    pub title: Option<String>,
    pub username: Option<String>,
    pub chat_type: Option<String>,
    pub error_text: Option<String>,
}

impl ChannelValidationResult {
    #[must_use]
    pub fn ok(
        chat_id: String,
        title: Option<String>,
        username: Option<String>,
        chat_type: Option<String>,
    ) -> Self {
        Self {
            success: true,
            chat_id: Some(chat_id),
            title,
            username,
            chat_type,
            error_text: None,
        }
    }

    #[must_use]
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error_text: Some(error.into()),
            ..Self::default()
        }
    }
}

/// Result of delivering or updating an inline keyboard message.
#[derive(Debug, Clone, Copy, Default)]
pub struct InlineDeliveryResult {
    pub delivered: bool,
    pub message_id: Option<i32>,
}

// ── String & Telegram error helpers ──────────────────────────────────────────

#[must_use]
pub fn contains_ci(haystack: Option<&str>, needle: &str) -> bool {
    let Some(text) = haystack else {
        return false;
    };
    if text.is_empty() || needle.is_empty() {
        return false;
    }
    text.to_lowercase().contains(&needle.to_lowercase())
}

#[must_use]
pub fn is_message_not_modified(result: &TelegramApiResult) -> bool {
    contains_ci(result.response_body.as_deref(), "message is not modified")
        || contains_ci(result.error_text.as_deref(), "message is not modified")
}

#[must_use]
pub fn is_delete_message_successful(result: &TelegramApiResult) -> bool {
    result.success
        || contains_ci(result.error_text.as_deref(), "message to delete not found")
        || contains_ci(
            result.response_body.as_deref(),
            "message to delete not found",
        )
}

#[must_use]
pub fn truncate_text_for_message(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let normalized = value.trim();
    let count = normalized.chars().count();
    if count <= max_chars {
        return normalized.to_string();
    }
    if max_chars <= 3 {
        return normalized.chars().take(max_chars).collect();
    }
    let prefix: String = normalized.chars().take(max_chars - 3).collect();
    format!("{prefix}...")
}

#[must_use]
pub fn format_admin_timestamp(dt: DateTime<Utc>, tz: Tz) -> String {
    dt.with_timezone(&tz).format("%d.%m.%Y %H:%M").to_string()
}

// ── Config & Data API Predicates ─────────────────────────────────────────────

#[must_use]
pub fn data_api_enabled(ports: &BotPorts, config: &BotRuntimeConfig) -> bool {
    config.data_api_configured() && ports.data_api.is_some()
}

#[must_use]
pub fn uses_data_api(ports: &BotPorts, config: &BotRuntimeConfig, region_id: &str) -> bool {
    data_api_enabled(ports, config) && source_id_for_region(region_id).is_some()
}

#[must_use]
pub fn is_setup_web_app_enabled(ports: &BotPorts, config: &BotRuntimeConfig) -> bool {
    (!data_api_enabled(ports, config) || config.bot.setup_web_app_authentication_enabled)
        && config.bot.setup_web_app_enabled
        && !config.bot.setup_web_app_url.trim().is_empty()
}

#[must_use]
pub fn requires_city(config: &BotRuntimeConfig, region_id: &str) -> bool {
    if is_oe_region(Some(region_id)) {
        return false;
    }
    config.requires_city(region_id)
}

/// Ordered `(region_id, display_name)` descriptors matching C# `GetOrderedRegions`.
#[must_use]
pub fn ordered_regions(ports: &BotPorts, config: &BotRuntimeConfig) -> Vec<(String, String)> {
    let api_on = data_api_enabled(ports, config);
    let mut list: Vec<(String, String)> = config
        .bot
        .region_sources
        .keys()
        .filter(|region| !is_oe_region(Some(region.as_str())) || api_on)
        .map(|region| (region.clone(), config.region_display_name(region)))
        .collect();
    list.sort_by(|a, b| ordinal_ignore_case_cmp(&a.0, &b.0));
    list
}

#[must_use]
pub fn try_resolve_region(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    input: &str,
) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let regions = ordered_regions(ports, config);
    if regions.is_empty() {
        return None;
    }
    if let Ok(index) = trimmed.parse::<usize>() {
        if let Some((region_id, _)) = index.checked_sub(1).and_then(|i| regions.get(i)) {
            return Some(region_id.clone());
        }
    }
    for (region_id, display_name) in regions {
        if ordinal_ignore_case_eq(&region_id, trimmed)
            || ordinal_ignore_case_eq(&display_name, trimmed)
        {
            return Some(region_id);
        }
    }
    None
}

// ── State Persistence & Blocked User Handling ────────────────────────────────

/// Persists the current `BotPersistentState` snapshot and publishes it to background loops.
/// Serializes writes via `state_save_lock` and clears `state_dirty` before awaiting so
/// concurrent `LocalSet` mutations during SQLite I/O are never silently lost.
/// Never holds a `RefCell` borrow across `.await`.
pub async fn save_state_snapshot(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> BotResult<()> {
    let db_path = config.state_db_path();
    let save_lock = state.borrow().state_save_lock();
    let _save_guard = save_lock.lock().await;
    let (snapshot, receipt_keys) = {
        let mut s = state.borrow_mut();
        let keys: Vec<String> = s
            .persistent
            .pending_web_app_receipts
            .keys()
            .cloned()
            .collect();
        s.state_dirty = false;
        (s.persistent.clone(), keys)
    };
    if let Err(err) = ports.state_store.save_state(&db_path, &snapshot).await {
        state.borrow_mut().state_dirty = true;
        return Err(err);
    }
    {
        let mut s = state.borrow_mut();
        for key in receipt_keys {
            s.persistent.pending_web_app_receipts.remove(&key);
        }
        s.check_schedule.mark_state_saved(std::time::Instant::now());
        s.publish_snapshot();
    }
    Ok(())
}

/// Checks if a failed Telegram send to `chat_id` means the user blocked the bot,
/// and applies the blocked-user pause transition in memory if so.
pub fn try_handle_blocked_user(
    state: &Rc<RefCell<BotRuntimeState>>,
    chat_id: i64,
    result: &TelegramApiResult,
) {
    if result.success {
        return;
    }
    if is_blocked_user_telegram_failure(
        &chat_id.to_string(),
        result.status_code,
        result.error_text.as_deref(),
    ) {
        let mut s = state.borrow_mut();
        s.apply_blocked_user_transition(chat_id, true, Utc::now(), false);
        s.publish_snapshot();
    }
}

/// Ensures the numeric Telegram bot user ID is cached (from runtime state, token prefix, or `getMe`).
pub async fn ensure_bot_user_id(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> Option<i64> {
    if let Some(id) = state.borrow().bot_user_id() {
        return Some(id);
    }
    if let Some((prefix, _)) = config.bot.bot_token.split_once(':') {
        if let Ok(parsed) = prefix.trim().parse::<i64>() {
            if parsed > 0 {
                state.borrow().set_bot_user_id(parsed);
                return Some(parsed);
            }
        }
    }
    if let Ok(me) = ports.telegram.get_me(&config.bot.bot_token).await {
        if me.success {
            if let Some(id) = me.bot_user_id.filter(|&v| v > 0) {
                state.borrow().set_bot_user_id(id);
                return Some(id);
            }
        }
    }
    None
}

// ── Safe Telegram Messaging Wrappers ─────────────────────────────────────────

pub async fn send_private_text_safe(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
    force_remove_reply_keyboard: bool,
) -> BotResult<TelegramApiResult> {
    let session_key_to_hide = if force_remove_reply_keyboard {
        None
    } else {
        let s = state.borrow();
        s.persistent
            .setup_sessions
            .iter()
            .find(|(_, sess)| sess.chat_id == chat_id && sess.setup_web_app_keyboard_shown)
            .map(|(k, _)| k.clone())
    };
    let remove_reply_keyboard = force_remove_reply_keyboard || session_key_to_hide.is_some();

    let result = ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.to_string(),
                text: text.to_string(),
                lane: SendLane::Interactive,
                remove_reply_keyboard,
                reply_to_message_id: None,
                message_thread_id: None,
                disable_notification: false,
            },
        )
        .await?;

    if result.success {
        if let Some(key) = session_key_to_hide {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&key) {
                sess.setup_web_app_keyboard_shown = false;
                sess.setup_web_app_message_id = None;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
    } else {
        try_handle_blocked_user(state, chat_id, &result);
    }

    Ok(result)
}

pub async fn send_navigation_failure(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<()> {
    let result = ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.to_string(),
                text: text.to_string(),
                lane: SendLane::Interactive,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: None,
                disable_notification: false,
            },
        )
        .await?;
    if !result.success {
        try_handle_blocked_user(state, chat_id, &result);
    }
    Ok(())
}

pub async fn send_interactive_sync_notice(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<()> {
    let encoded = sanitize_for_telegram_html(text);
    let result = ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.to_string(),
                text: encoded,
                lane: SendLane::Interactive,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: None,
                disable_notification: false,
            },
        )
        .await?;
    if !result.success {
        try_handle_blocked_user(state, chat_id, &result);
    }
    Ok(())
}

pub async fn answer_callback_query_safe(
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

pub async fn try_delete_message_silently(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    message_id: i32,
) {
    if message_id <= 0 || chat_id == 0 {
        return;
    }
    let _ = ports
        .telegram
        .delete_message(
            &config.bot.bot_token,
            &chat_id.to_string(),
            message_id,
            SendLane::Interactive,
        )
        .await;
}

pub async fn retire_inline_controls(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    message_id: i32,
) {
    if message_id <= 0 || chat_id == 0 {
        return;
    }
    let _ = ports
        .telegram
        .remove_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            message_id,
            SendLane::Interactive,
        )
        .await;
}

pub async fn send_or_edit_inline_keyboard_result(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    edit_message_id: Option<i32>,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<InlineDeliveryResult> {
    if let Some(mid) = edit_message_id.filter(|&id| id > 0) {
        let edit_res = ports
            .telegram
            .edit_inline_keyboard(
                &config.bot.bot_token,
                chat_id,
                mid,
                text,
                rows,
                SendLane::Interactive,
            )
            .await?;
        if edit_res.success || is_message_not_modified(&edit_res) {
            return Ok(InlineDeliveryResult {
                delivered: true,
                message_id: Some(mid),
            });
        }
    }

    let send_res = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            rows,
            SendLane::Interactive,
        )
        .await?;
    if send_res.success {
        if let Some(old_mid) =
            edit_message_id.filter(|&id| id > 0 && Some(id) != send_res.message_id)
        {
            retire_inline_controls(ports, config, chat_id, old_mid).await;
        }
        return Ok(InlineDeliveryResult {
            delivered: true,
            message_id: send_res.message_id,
        });
    }

    try_handle_blocked_user(state, chat_id, &send_res);
    send_navigation_failure(
        state,
        ports,
        config,
        chat_id,
        "Не вдалося оновити картку. Спробуйте натиснути кнопку ще раз.",
    )
    .await?;
    Ok(InlineDeliveryResult {
        delivered: false,
        message_id: None,
    })
}

pub async fn send_or_edit_inline_keyboard(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    edit_message_id: Option<i32>,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<bool> {
    Ok(send_or_edit_inline_keyboard_result(
        state,
        ports,
        config,
        chat_id,
        edit_message_id,
        text,
        rows,
    )
    .await?
    .delivered)
}

// ── Interactive Sync Queueing ────────────────────────────────────────────────

#[must_use]
pub fn interactive_sync_target_for_sub(sub: &ChannelSubscriptionState) -> String {
    interactive_sync_target_fingerprint(
        sub.owner_user_id,
        &sub.channel_chat_id,
        sub.message_thread_id,
        &sub.region_id,
        &sub.city,
        &sub.street,
        &sub.house,
        sub.manual_group_key.as_deref(),
        sub.is_all_groups_subscription,
        &sub.selected_line_id,
    )
}

#[expect(clippy::too_many_arguments, reason = "Matches C# FSM helper signature")]
pub async fn queue_interactive_sync(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    reply_chat_id: i64,
    owner_user_id: i64,
    subscription_id: Option<&str>,
    initial_publication: bool,
    kind: &str,
) -> String {
    if owner_user_id <= 0 || reply_chat_id != owner_user_id {
        return "Запустіть перевірку у власному приватному чаті з ботом.".to_string();
    }
    let db_path = config.state_db_path();
    let (fingerprint, need_save) = {
        let s = state.borrow();
        let fp = if let Some(sub_id) = subscription_id {
            let Some(sub) = s.persistent.subscriptions.get(sub_id) else {
                return "Підписку змінено або видалено. Оновіть список адрес.".to_string();
            };
            if sub.owner_user_id != owner_user_id {
                return "Підписку змінено або видалено. Оновіть список адрес.".to_string();
            }
            if !sub.enabled {
                return "Надсилання в цей чат призупинено. Увімкніть його в налаштуваннях, щоб отримати графік.".to_string();
            }
            Some(interactive_sync_target_for_sub(sub))
        } else {
            None
        };
        (fp, s.state_dirty)
    };

    let mut dedup_key = match (subscription_id, fingerprint.as_deref()) {
        (Some(sub_id), Some(fp)) => format!("subscription:{sub_id}:{fp}"),
        _ => format!("owner:{owner_user_id}"),
    };
    if kind == TEMPLATE_EDITOR_QUIET_REFRESH_KIND {
        dedup_key.push(':');
        dedup_key.push_str(kind);
    }

    if need_save && save_state_snapshot(state, ports, config).await.is_err() {
        return "Не вдалося зберегти запит перевірки. Спробуйте ще раз за хвилину.".to_string();
    }

    let job = InteractiveSyncJob {
        id: 0,
        dedup_key,
        owner_user_id,
        reply_chat_id,
        subscription_id: subscription_id.map(str::to_string),
        target_fingerprint: fingerprint,
        initial_publication,
        kind: kind.to_string(),
        previous_group_key: None,
        attempts: 0,
    };

    match ports
        .ops_store
        .enqueue_interactive_sync(&db_path, &job)
        .await
    {
        Ok(InteractiveSyncEnqueueOutcome::Added) => {
            if kind == "manual" {
                let id = uuid::Uuid::new_v4().simple().to_string();
                let _ = ports.ops_store.record_setup_progress(
                    &db_path, &id, dtek_storage::setup_attempts::Progress::Check, Utc::now()
                ).await;
            }
            "Перевірку додано до черги. Повідомлю результат.".to_string()
        }
        Ok(InteractiveSyncEnqueueOutcome::AlreadyQueued) => {
            "Перевірка вже в черзі або виконується.".to_string()
        }
        Ok(InteractiveSyncEnqueueOutcome::QueueFull) => {
            "Черга перевірок заповнена. Спробуйте за хвилину.".to_string()
        }
        Err(_) => "Не вдалося зберегти запит перевірки. Спробуйте ще раз за хвилину.".to_string(),
    }
}

// ── Subscription & Group Domain Helpers ──────────────────────────────────────

/// Returns subscriptions owned by `user_id` sorted identically to C# `GetOwnedSubscriptions`.
#[must_use]
pub fn owned_subscriptions_sorted(
    state: &BotRuntimeState,
    user_id: i64,
) -> Vec<ChannelSubscriptionState> {
    let mut list: Vec<ChannelSubscriptionState> = state
        .persistent
        .subscriptions
        .values()
        .filter(|sub| sub.owner_user_id == user_id)
        .cloned()
        .collect();
    list.sort_by(|a, b| {
        ordinal_ignore_case_cmp(&a.channel_display_name, &b.channel_display_name)
            .then_with(|| ordinal_ignore_case_cmp(&a.address_label, &b.address_label))
            .then_with(|| ordinal_ignore_case_cmp(&a.subscription_id, &b.subscription_id))
    });
    list
}

#[must_use]
pub fn has_automatic_group_address(row: &ChannelSubscriptionState) -> bool {
    !row.is_all_groups_subscription
        && !row.house.trim().is_empty()
        && (!row.street.trim().is_empty() || !row.city.trim().is_empty())
}

#[must_use]
pub fn supports_dtek_house_outage_notifications(sub: &ChannelSubscriptionState) -> bool {
    has_automatic_group_address(sub) && supports_address_collection(Some(&sub.region_id))
}

#[must_use]
pub fn supports_schedule_reminders(sub: &ChannelSubscriptionState) -> bool {
    !sub.is_all_groups_subscription && supports_address_collection(Some(&sub.region_id))
}

#[must_use]
pub fn manage_config_fingerprint_for_sub(row: &ChannelSubscriptionState, context: &str) -> String {
    let created = format_iso8601_o(row.created_at_utc);
    let reminder_at = row.reminder_configured_at_utc.map(format_iso8601_o);
    let sound_context;
    let context = if context == "emergency_sound" {
        sound_context = format!(
            "emergency_sound:{}",
            row.post_appearance_settings
                .as_ref()
                .is_none_or(|s| s.emergency_sound_enabled)
        );
        sound_context.as_str()
    } else {
        context
    };
    manage_configuration_fingerprint(
        context,
        &row.subscription_id,
        row.owner_user_id,
        &created,
        &row.region_id,
        &row.city,
        &row.street,
        &row.house,
        &row.channel_chat_id,
        row.message_thread_id,
        row.is_all_groups_subscription,
        row.manual_group_key.as_deref(),
        &row.selected_line_id,
        row.enabled,
        row.notify_on_schedule_changes,
        row.notify_on_outage_info_changes,
        row.delete_old_message_on_schedule_update,
        row.reminder_minutes,
        reminder_at.as_deref(),
        row.dtek_outage_emergency_only,
        row.notify_on_restoration_time_changes,
    )
}

#[must_use]
pub fn build_address_label_exact(
    region_name: &str,
    city: &str,
    street: &str,
    house: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !region_name.trim().is_empty() {
        parts.push(region_name.trim().to_string());
    }
    if !city.trim().is_empty() {
        parts.push(city.trim().to_string());
    }
    let street_house = format!("{} {}", street.trim(), house.trim())
        .trim()
        .to_string();
    if !street_house.is_empty() {
        parts.push(street_house);
    }
    parts.join(", ")
}

#[must_use]
pub fn format_group_value_for_ui(value: Option<&str>, unknown_text: &str) -> String {
    if let Some(num) = try_extract_group_number(value) {
        return num;
    }
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => v.to_string(),
        None => unknown_text.to_string(),
    }
}

#[must_use]
pub fn resolve_subscription_group_text_for_ui(
    sub: &ChannelSubscriptionState,
    unknown_text: &str,
) -> String {
    if sub.is_all_groups_subscription {
        return ALL_GROUPS_GROUP_TEXT.to_string();
    }
    if sub
        .manual_group_key
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return resolve_group_text_for_ui(
            sub.group_label.as_deref(),
            sub.group_key.as_deref(),
            unknown_text,
        );
    }

    const MANUAL_MARKER: &str = "(вручну)";
    let mut group_label = sub.group_label.as_deref().map(str::trim).unwrap_or("");
    while group_label.to_lowercase().ends_with(MANUAL_MARKER) {
        let keep_chars = group_label
            .chars()
            .count()
            .saturating_sub(MANUAL_MARKER.chars().count());
        let cut_byte = group_label
            .char_indices()
            .nth(keep_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        group_label = group_label[..cut_byte].trim_end();
    }
    let base = resolve_group_text_for_ui(
        (!group_label.is_empty()).then_some(group_label),
        sub.manual_group_key.as_deref(),
        unknown_text,
    );
    format!("{base} (вручну)")
}

fn resolve_group_text_for_ui(
    group_label: Option<&str>,
    group_key: Option<&str>,
    unknown_text: &str,
) -> String {
    if let Some(label) = group_label.filter(|s| !s.trim().is_empty()) {
        return format_group_value_for_ui(Some(label), unknown_text);
    }
    format_group_value_for_ui(group_key, unknown_text)
}

#[must_use]
pub fn is_chat_with_bot_subscription(sub: &ChannelSubscriptionState) -> bool {
    sub.channel_chat_id
        .trim()
        .parse::<i64>()
        .ok()
        .is_some_and(|cid| cid == sub.owner_user_id)
}

#[must_use]
pub fn build_manage_chat_display_name(sub: &ChannelSubscriptionState) -> String {
    if sub.channel_chat_id == sub.owner_user_id.to_string() {
        "Сповіщення в боті".to_string()
    } else if sub.channel_display_name.trim().is_empty() {
        sub.channel_chat_id.clone()
    } else {
        sub.channel_display_name.trim().to_string()
    }
}

#[must_use]
pub fn try_build_topic_display_text(sub: &ChannelSubscriptionState) -> Option<String> {
    let tid = sub.message_thread_id.filter(|&id| id > 0)?;
    match sub
        .message_thread_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => Some(format!("{name} ({tid})")),
        None => Some(tid.to_string()),
    }
}

#[must_use]
pub fn publication_line_identity(line_id: Option<&str>) -> String {
    let trimmed = line_id.map(str::trim).unwrap_or("");
    if !trimmed.is_empty() && !trimmed.starts_with("reference-") {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn normalized_thread_id(thread_id: Option<i32>) -> Option<i32> {
    thread_id.filter(|&id| id > 0)
}

fn is_same_publication_target(
    local: &ChannelSubscriptionState,
    owner_id: i64,
    chat_id: &str,
    thread_id: Option<i32>,
    region_id: &str,
) -> bool {
    local.owner_user_id == owner_id
        && local.channel_chat_id == chat_id
        && normalized_thread_id(local.message_thread_id) == normalized_thread_id(thread_id)
        && local.region_id.eq_ignore_ascii_case(region_id)
}

#[expect(clippy::too_many_arguments, reason = "Matches C# FSM helper signature")]
fn is_same_house_target(
    local: &ChannelSubscriptionState,
    owner_id: i64,
    chat_id: &str,
    thread_id: Option<i32>,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
) -> bool {
    is_same_publication_target(local, owner_id, chat_id, thread_id, region_id)
        && data_api_settlement(&local.region_id, &local.city)
            == data_api_settlement(region_id, city)
        && local.street == street
        && local.house == house
}

/// Exact port of `PublicationFlow.FindExistingPublication`.
#[expect(clippy::too_many_arguments, reason = "Matches C# FSM helper signature")]
#[must_use]
pub fn find_existing_publication<'a>(
    subscriptions: impl Iterator<Item = &'a ChannelSubscriptionState>,
    owner_id: i64,
    chat_id: &str,
    thread_id: Option<i32>,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
    manual_group_key: Option<&str>,
    all_groups: bool,
    line_id: Option<&str>,
    selected_group_key: Option<&str>,
) -> Option<&'a ChannelSubscriptionState> {
    crate::publication::flow::find_existing_publication_in(
        subscriptions,
        &crate::publication::flow::PublicationLookupQuery {
            owner_id,
            chat_id,
            thread_id,
            region_id,
            city,
            street,
            house,
            manual_group_key,
            all_groups,
            line_id,
            selected_group_key,
        },
    )
}

fn same_house_destination(
    other: &ChannelSubscriptionState,
    publication: &ChannelSubscriptionState,
) -> bool {
    !publication.is_all_groups_subscription
        && !publication.house.is_empty()
        && !other.is_all_groups_subscription
        && !other
            .subscription_id
            .eq_ignore_ascii_case(&publication.subscription_id)
        && is_same_house_target(
            other,
            publication.owner_user_id,
            &publication.channel_chat_id,
            publication.message_thread_id,
            &publication.region_id,
            &publication.city,
            &publication.street,
            &publication.house,
        )
}

pub(super) fn same_house_line(
    other: &ChannelSubscriptionState,
    publication: &ChannelSubscriptionState,
) -> bool {
    same_house_destination(other, publication)
        && publication_line_identity(Some(&other.selected_line_id))
            == publication_line_identity(Some(&publication.selected_line_id))
}

#[must_use]
pub fn publication_button_hint(
    publication: &ChannelSubscriptionState,
    all_owned: &[ChannelSubscriptionState],
) -> String {
    let siblings: Vec<&ChannelSubscriptionState> = all_owned
        .iter()
        .filter(|other| same_house_destination(other, publication))
        .collect();
    if siblings.is_empty() {
        return String::new();
    }
    let group_hint = |sub: &ChannelSubscriptionState| -> String {
        let g = sub
            .manual_group_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(sub.group_key.as_deref());
        let Some(raw) = g.filter(|s| !s.trim().is_empty()) else {
            return String::new();
        };
        match try_extract_group_number(Some(raw)) {
            Some(num) => format!("гр. {num}"),
            None => clean_button_text(Some(raw)),
        }
    };
    let group = group_hint(publication);
    let line = publication_line_identity(Some(&publication.selected_line_id));
    // Older records may point to exactly the same line in the same chat.
    // Number these connections consistently, even across pages.
    if siblings
        .iter()
        .any(|other| same_house_line(other, publication) && group_hint(other) == group)
    {
        let earlier = siblings
            .iter()
            .filter(|other| {
                (other.created_at_utc, &other.subscription_id)
                    < (publication.created_at_utc, &publication.subscription_id)
            })
            .count();
        return format!("№{}", earlier + 1);
    }
    let hint = if !line.is_empty()
        && (group.is_empty() || siblings.iter().any(|other| group_hint(other) == group))
    {
        format!("лінія {line}")
    } else {
        group
    };
    fit_button_label(Some(&hint), PUBLICATION_HINT_MAX_LENGTH)
}

#[must_use]
pub fn build_manage_chat_button_text(
    sub: &ChannelSubscriptionState,
    group_hint: Option<&str>,
) -> String {
    const SEPARATOR: &str = " → ";
    let icon = if sub.enabled { "✅" } else { "⏸" };
    let suffix = match group_hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => format!(
            " · {}",
            fit_button_label(Some(h), PUBLICATION_HINT_MAX_LENGTH)
        ),
        None => String::new(),
    };
    let budget = BUTTON_LABEL_MAX_LENGTH
        .saturating_sub(SEPARATOR.chars().count() + button_text_length(&suffix))
        .max(12);
    let chat = build_manage_chat_display_name(sub);
    let chat_share = if suffix.is_empty() {
        (budget / 2).max(10)
    } else {
        (budget / 3).max(6)
    };
    let address_budget =
        budget.saturating_sub(button_text_length(&clean_button_text(Some(&chat))).min(chat_share));
    let label_tail = sub
        .address_label
        .split_once(", ")
        .map(|(_, rest)| rest.trim())
        .unwrap_or_else(|| sub.address_label.trim());
    let address = if sub.street.trim().is_empty() && sub.house.trim().is_empty() {
        fit_button_label(
            Some(if label_tail.is_empty() {
                "Без адреси"
            } else {
                label_tail
            }),
            address_budget,
        )
    } else {
        fit_address_button_label(
            sub.street.trim().is_empty().then_some(sub.city.as_str()),
            Some(&sub.street),
            Some(&sub.house),
            address_budget,
        )
    };
    let chat_budget = budget.saturating_sub(button_text_length(&address));
    format!(
        "{icon} {}{SEPARATOR}{address}{suffix}",
        fit_button_label(Some(&chat), chat_budget)
    )
}

pub fn leave_all_groups_mode(
    config: &BotRuntimeConfig,
    sub: &mut ChannelSubscriptionState,
    group_only_key: Option<&str>,
) {
    if !sub.is_all_groups_subscription {
        // Both manual group selectors overwrite group_key before the next sync.
        // Older posts lack a group tag, so preserve the old group while it is known.
        if let (Some(next), Some(previous)) = (
            group_only_key,
            sub.manual_group_key.as_deref().or(sub.group_key.as_deref()),
        ) {
            if !previous.trim().is_empty() && !previous.eq_ignore_ascii_case(next) {
                for day in sub.day_messages.values_mut() {
                    if day.message_id > 0 && day.published_group_key.trim().is_empty() {
                        day.published_group_key = previous.to_string();
                    }
                }
            }
        }
        return;
    }
    sub.is_all_groups_subscription = false;
    for day in sub.day_messages.values_mut() {
        day.content_hash.clear();
        day.notification_hash.clear();
        day.schedule_slots_summary.clear();
        day.published_schedule_halves_json.clear();
        day.advance_no_outages_notification_hash = None;
        PublishDeduplicationHelper::clear_pending_send(day);
    }
    if let Some(group_key) = group_only_key.filter(|s| !s.trim().is_empty()) {
        let region = config.region_display_name(&sub.region_id);
        sub.address_label = build_group_only_address_label(Some(&region), group_key);
    }
}

pub fn remember_owner_notified_sync_error(sub: &mut ChannelSubscriptionState) {
    if sub
        .last_sync_error
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty())
    {
        sub.last_owner_notified_sync_error = None;
    }
}

/// Resolves an owned subscription by ID, chat_id (including `-100`/negative expansion), or `@display_name`.
pub fn try_resolve_owned_subscription_key(
    owned: &[ChannelSubscriptionState],
    raw_input: &str,
) -> Result<String, String> {
    let default_err = "Виберіть графік через /schedule.".to_string();
    let input = raw_input.trim();
    if input.is_empty() {
        return Err(default_err);
    }
    if let Some(found) = owned
        .iter()
        .find(|x| x.subscription_id.eq_ignore_ascii_case(input))
    {
        return Ok(found.subscription_id.clone());
    }

    let try_single =
        |predicate: &dyn Fn(&ChannelSubscriptionState) -> bool| -> Option<Result<String, String>> {
            let matches: Vec<&ChannelSubscriptionState> =
                owned.iter().filter(|x| predicate(x)).collect();
            match matches.as_slice() {
                [] => None,
                [single] => Some(Ok(single.subscription_id.clone())),
                _ => Some(Err(
                    "Для цього чату знайдено кілька адрес. Вкажіть id підписки.".to_string(),
                )),
            }
        };

    if let Some(res) = try_single(&|x| x.channel_chat_id.eq_ignore_ascii_case(input)) {
        return res;
    }

    if let Ok(num) = input.parse::<i64>() {
        if num > 0 {
            let sg = format!("-100{num}");
            if let Some(res) = try_single(&|x| x.channel_chat_id.eq_ignore_ascii_case(&sg)) {
                return res;
            }
            let neg = format!("-{num}");
            if let Some(res) = try_single(&|x| x.channel_chat_id.eq_ignore_ascii_case(&neg)) {
                return res;
            }
        }
    }

    if input.starts_with('@') {
        if let Some(res) = try_single(&|x| ordinal_ignore_case_eq(&x.channel_display_name, input)) {
            return res;
        }
    }

    Err(default_err)
}

/// Looks up an owned subscription in `BotRuntimeState` by full ID, `~<hash>` selector, or chat_id.
#[must_use]
pub fn find_owned_subscription_by_selector(
    state: &BotRuntimeState,
    user_id: i64,
    key_or_selector: &str,
) -> Option<ChannelSubscriptionState> {
    let trimmed = key_or_selector.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(sub) = state.find_owned_subscription(user_id, trimmed) {
        return Some(sub.clone());
    }
    let owned = owned_subscriptions_sorted(state, user_id);
    if let Ok(resolved) = try_resolve_owned_subscription_key(&owned, trimmed) {
        return state
            .persistent
            .subscriptions
            .get(&resolved)
            .filter(|s| s.owner_user_id == user_id)
            .cloned();
    }
    None
}

// ── Catalog & Schedule Extraction ────────────────────────────────────────────

/// Resolves user input against a Data API catalog while preserving the exact raw supplier key
/// (`TelegramChannelOutageBotHostedService.DataApi.cs:38-48`).
///
/// 1. Exact ordinal match wins immediately and returns the raw entry untouched.
/// 2. Otherwise, if `normalize_search_text(input)` uniquely matches exactly one entry, returns
///    that raw entry untouched (never trims or uses `compact_match`).
#[must_use]
pub fn resolve_data_api_catalog_value(values: &[String], input: &str) -> Option<String> {
    if let Some(exact) = values.iter().find(|value| value.as_str() == input) {
        return Some(exact.clone());
    }
    let query = normalize_search_text(input);
    if query.is_empty() {
        return None;
    }
    let mut matches = values
        .iter()
        .filter(|value| normalize_search_text(value) == query)
        .take(2);
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first.clone())
}

#[must_use]
pub fn try_resolve_exact_catalog_value(values: &[String], input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized_input = normalize_search_text(trimmed);
    let compact_input = normalize_compact_search_text(trimmed);
    let mut normalized_match: Option<String> = None;
    let mut compact_match: Option<String> = None;

    for raw in values {
        let candidate = raw.trim();
        if candidate.is_empty() {
            continue;
        }
        if ordinal_ignore_case_eq(candidate, trimmed) {
            return Some(candidate.to_string());
        }
        if normalized_match.is_none()
            && !normalized_input.is_empty()
            && normalize_search_text(candidate) == normalized_input
        {
            normalized_match = Some(candidate.to_string());
            continue;
        }
        if compact_match.is_none()
            && !compact_input.is_empty()
            && normalize_compact_search_text(candidate) == compact_input
        {
            compact_match = Some(candidate.to_string());
        }
    }

    normalized_match.or(compact_match)
}

// ── Data API Address / Line Helpers ──────────────────────────────────────────

#[must_use]
pub fn data_api_address_matches(
    local: &ChannelSubscriptionState,
    remote: &DtekDataApiSubscription,
) -> bool {
    source_id_for_region(&local.region_id) == Some(remote.source_id.as_str())
        && data_api_settlement(&local.region_id, &local.city) == remote.settlement
        && local.street == remote.street
        && local.house == remote.building
}

/// Only live address evidence can be offered for automatic confirmation.
/// Legacy previews may still use the separate regional fallback below.
#[must_use]
pub(super) fn confirmed_setup_address_lines(
    row: &DtekDataApiSubscription,
) -> Vec<SetupAddressLine> {
    let unverified = |status: &str| {
        matches!(
            status,
            "retained"
                | "waiting"
                | "invalid"
                | "pending"
                | "stale"
                | "missing"
                | "unavailable"
                | "error"
                | "context_only"
                | "reference_only"
        )
    };
    if row.is_stale
        || row.availability.as_deref().is_some_and(unverified)
        || row
            .data_status
            .as_ref()
            .is_some_and(|status| unverified(&status.status))
        || row.state.as_ref().is_some_and(|state| {
            state.get("address_available").and_then(Value::as_bool) == Some(false)
                || state.get("context_only").and_then(Value::as_bool) == Some(true)
                || state.get("schedule_applicable").and_then(Value::as_bool) == Some(false)
                || state
                    .pointer("/schedule_status/availability")
                    .and_then(Value::as_str)
                    .is_some_and(|status| {
                        // A confirmed group may still have no schedule for today.
                        unverified(status)
                            && !(status == "unavailable"
                                && state.pointer("/schedule_status/reason").and_then(Value::as_str)
                                    == Some("schedule_not_published"))
                    })
        })
    {
        return Vec::new();
    }
    let Some(lines) = row
        .state
        .as_ref()
        .and_then(|s| s.get("lines"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    if lines.iter().any(|line| {
        line.pointer("/schedule/context_only")
            .and_then(Value::as_bool)
            == Some(true)
            || line
                .get("group")
                .and_then(Value::as_str)
                .and_then(crate::parsing::try_normalize_manual_group_key)
                .is_none()
    }) {
        return Vec::new();
    }
    address_state_lines(row)
}

fn address_state_lines(row: &DtekDataApiSubscription) -> Vec<SetupAddressLine> {
    if let Some(lines_array) = row
        .state
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("lines"))
        .and_then(Value::as_array)
    {
        let mut lines = Vec::new();
        let mut idx = 1usize;
        for line in lines_array {
            if let Some(obj) = line.as_object() {
                if let Some(group) = obj
                    .get("group")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let id = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| idx.to_string());
                    let label = obj
                        .get("label")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Лінія {idx}"));
                    let group_label = obj
                        .get("group_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| build_manual_group_label(group));
                    lines.push(SetupAddressLine {
                        id,
                        label,
                        group_key: group.to_string(),
                        group_label,
                    });
                    idx += 1;
                }
            }
        }
        if !lines.is_empty() {
            return lines;
        }
    }

    Vec::new()
}

#[must_use]
pub fn read_setup_address_lines(row: &DtekDataApiSubscription) -> Vec<SetupAddressLine> {
    let lines = address_state_lines(row);
    if !lines.is_empty() {
        return lines;
    }
    if let Some(fallback) = &row.schedule_fallback {
        if !fallback.groups.is_empty() {
            let mut fallback_lines = Vec::new();
            let mut idx = 1usize;
            for group in &fallback.groups {
                let g = group.trim();
                if !g.is_empty() {
                    fallback_lines.push(SetupAddressLine {
                        id: idx.to_string(),
                        label: format!("Лінія {idx}"),
                        group_key: g.to_string(),
                        group_label: build_manual_group_label(g),
                    });
                    idx += 1;
                }
            }
            if !fallback_lines.is_empty() {
                return fallback_lines;
            }
        }
    }
    Vec::new()
}

/// Converts a `DtekDataApiSubscription` into a `DtekAddressLookupResult` for line/group confirmation.
#[must_use]
pub fn data_api_to_legacy_lookup(
    row: &DtekDataApiSubscription,
    selected_line_id: Option<&str>,
) -> DtekAddressLookupResult {
    let lines = read_setup_address_lines(row);
    if lines.is_empty() {
        return DtekAddressLookupResult {
            success: false,
            disposition: DtekAddressLookupDisposition::Waiting,
            ..DtekAddressLookupResult::default()
        };
    }

    let wanted = publication_line_identity(selected_line_id);
    let chosen = if !wanted.is_empty() {
        lines.iter().find(|l| l.id == wanted)
    } else if lines.len() == 1 {
        lines.first()
    } else {
        None
    };

    if let Some(line) = chosen {
        DtekAddressLookupResult {
            line_id: Some(line.id.clone()),
            line_count: lines.len() as i32,
            requires_line_selection: false,
            group_key: Some(line.group_key.clone()),
            group_label: Some(line.group_label.clone()),
            success: true,
            disposition: DtekAddressLookupDisposition::Normal,
            data_status: row.data_status.clone(),
            ..DtekAddressLookupResult::default()
        }
    } else {
        DtekAddressLookupResult {
            line_count: lines.len() as i32,
            requires_line_selection: lines.len() > 1,
            success: false,
            disposition: DtekAddressLookupDisposition::Waiting,
            data_status: row.data_status.clone(),
            ..DtekAddressLookupResult::default()
        }
    }
}

// ── History & Schedule Preview Helpers ───────────────────────────────────────

pub fn prune_daily_change_history(
    sub: &mut ChannelSubscriptionState,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> bool {
    let today_local = now_utc.with_timezone(&tz).date_naive();
    let original_len = sub.change_history.len();
    sub.change_history
        .retain(|item| item.timestamp_utc.with_timezone(&tz).date_naive() == today_local);
    sub.change_history.sort_by_key(|item| item.timestamp_utc);
    sub.change_history.len() != original_len
}

#[must_use]
pub fn build_history_txt_file_name(
    sub: &ChannelSubscriptionState,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> String {
    let date_part = now_utc.with_timezone(&tz).format("%Y%m%d");
    let id_part = sanitize_file_name_part(Some(&sub.subscription_id), 48);
    format!("history-{date_part}-{id_part}.txt")
}

#[must_use]
pub fn build_daily_history_text(
    sub: &ChannelSubscriptionState,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> String {
    let date_label = now_utc.with_timezone(&tz).format("%d.%m.%Y");
    let mut history = sub.change_history.clone();
    history.sort_by_key(|x| x.timestamp_utc);

    let mut out = format!(
        "Історія змін за {date_label}\nАдреса: {}\nЧат: {}\n\n",
        sub.address_label, sub.channel_display_name
    );
    if history.is_empty() {
        out.push_str("За поточну добу змін не зафіксовано.");
        return out;
    }
    for item in history {
        let local_time = item.timestamp_utc.with_timezone(&tz).format("%H:%M:%S");
        let summary = if item.summary.trim().is_empty() {
            "Без опису."
        } else {
            item.summary.trim()
        };
        out.push_str(&format!("• {local_time} — {summary}\n"));
    }
    out.trim_end().to_string()
}

#[must_use]
pub fn build_daily_history_messages(
    sub: &ChannelSubscriptionState,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Vec<String> {
    let date_label = now_utc.with_timezone(&tz).format("%d.%m.%Y");
    let mut history = sub.change_history.clone();
    history.sort_by_key(|x| x.timestamp_utc);

    let header = format!(
        "Історія змін за {date_label}\nАдреса: {}\nЧат: {}",
        sanitize_for_telegram_html(&sub.address_label),
        sanitize_for_telegram_html(&sub.channel_display_name)
    );
    if history.is_empty() {
        return vec![format!("{header}\n\nЗа поточну добу змін не зафіксовано.")];
    }

    let available_body = TELEGRAM_TEXT_SAFE_MAX_LENGTH
        .saturating_sub(header.chars().count() + DAILY_HISTORY_PAGE_INFO_RESERVE_LENGTH)
        .max(600);
    let mut page_bodies: Vec<String> = Vec::new();
    let mut current = String::new();

    for item in history {
        let local_time = item.timestamp_utc.with_timezone(&tz).format("%H:%M:%S");
        let summary_raw = truncate_text_for_message(
            if item.summary.trim().is_empty() {
                "Без опису."
            } else {
                &item.summary
            },
            DAILY_HISTORY_SUMMARY_MAX_LENGTH,
        );
        let summary = sanitize_for_telegram_html(&summary_raw);
        let line =
            crate::admin::truncate_diagnostic_text(&format!("• {local_time} — {summary}"), available_body);
        if !current.is_empty()
            && current.chars().count() + 1 + line.chars().count() > available_body
        {
            page_bodies.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(&line);
    }
    if !current.is_empty() {
        page_bodies.push(current);
    }

    let total = page_bodies.len();
    page_bodies
        .into_iter()
        .enumerate()
        .map(|(idx, body)| {
            let mut page = String::new();
            page.push_str(&header);
            page.push('\n');
            if total > 1 {
                page.push_str(&format!("Сторінка {}/{total}\n", idx + 1));
            }
            page.push('\n');
            page.push_str(&body);
            crate::admin::truncate_diagnostic_text(&page, TELEGRAM_TEXT_SAFE_MAX_LENGTH)
        })
        .collect()
}

/// Use the same publication and group checks for buttons, previews and manual sends.
pub(super) fn usable_day(sub: &ChannelSubscriptionState, day: &DayMessageState) -> bool {
    let slots = day.schedule_slots_summary.trim();
    let group = sub.manual_group_key.as_ref().or(sub.group_key.as_ref());
    day.message_id > 0
        && day
            .pending_publish_operation_key
            .as_deref()
            .is_none_or(|key| key.trim().is_empty())
        && !slots.is_empty()
        && !matches!(slots, "дані графіка недоступні" | "невідомо")
        && (day.published_group_key.trim().is_empty()
            || group.is_some_and(|g| g.eq_ignore_ascii_case(&day.published_group_key)))
}

#[must_use]
pub fn try_resolve_manage_schedule_day_preview(
    sub: &ChannelSubscriptionState,
    day_selector: &str,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> (Option<DayMessageState>, &'static str) {
    let selector = day_selector.trim().to_ascii_lowercase();
    let now_local = now_utc.with_timezone(&tz).date_naive();
    let (target_date, day_label) = match selector.as_str() {
        "today" => (Some(now_local), "сьогодні"),
        "tomorrow" => (now_local.succ_opt(), "завтра"),
        _ => (None, "обраний день"),
    };
    let Some(target) = target_date else {
        return (None, day_label);
    };
    let day = sub
        .day_messages
        .values()
        .filter(|day| day.day_epoch > 0 && usable_day(sub, day))
        .filter(|day| {
            DateTime::<Utc>::from_timestamp(day.day_epoch, 0)
                .is_some_and(|dt| dt.with_timezone(&tz).date_naive() == target)
        })
        .min_by_key(|day| day.day_epoch)
        .cloned();
    (day, day_label)
}

#[must_use]
pub fn try_parse_manage_send_day_payload(payload: &str) -> Option<(&str, &str, i32, &str)> {
    let mut parts = payload.split('|');
    let selector = parts.next()?.trim();
    let epoch = parts.next()?;
    let page = parts.next()?.parse::<i32>().ok()?;
    let version = parts.next()?;
    if selector.is_empty()
        || epoch.parse::<i64>().ok()? <= 0
        || page < 0
        || version.is_empty()
        || parts.next().is_some()
    {
        return None;
    }
    Some((selector, epoch, page, version))
}

// ── Channel Input Resolution & Access Validation ─────────────────────────────

fn is_allowed_forward_chat_type(
    chat_type: Option<&str>,
    allow_group_like_forward: bool,
    allow_private_chat: bool,
) -> bool {
    let normalized = chat_type.map(|t| t.trim().to_ascii_lowercase());
    match normalized.as_deref() {
        Some("channel") => true,
        Some("private") => allow_private_chat,
        Some("supergroup" | "group" | "private_group" | "private_supergroup") => {
            allow_group_like_forward
        }
        _ => false,
    }
}

fn try_resolve_channel_chat_id(
    chat: Option<&TelegramChatDto>,
    allow_group_like_forward: bool,
    allow_private_chat: bool,
) -> Option<String> {
    let c = chat?;
    if c.id == 0 {
        return None;
    }
    if !is_allowed_forward_chat_type(
        c.chat_type.as_deref(),
        allow_group_like_forward,
        allow_private_chat,
    ) {
        return None;
    }
    Some(c.id.to_string())
}

#[must_use]
pub fn try_resolve_channel_input(
    message: &TelegramMessageDto,
    allow_group_like_forward: bool,
    allow_private_chat: bool,
) -> Option<String> {
    if let Some(id) = try_resolve_channel_chat_id(
        message.forward_from_chat.as_ref(),
        allow_group_like_forward,
        allow_private_chat,
    ) {
        return Some(id);
    }

    if let Some(origin) = &message.forward_origin {
        let origin_type = origin
            .origin_type
            .as_deref()
            .map(|t| t.trim().to_ascii_lowercase());
        if origin_type.as_deref() == Some("channel") {
            if let Some(id) = try_resolve_channel_chat_id(
                origin.chat.as_ref(),
                allow_group_like_forward,
                allow_private_chat,
            ) {
                return Some(id);
            }
        }
        if origin_type.as_deref() == Some("chat") {
            if let Some(id) = try_resolve_channel_chat_id(
                origin.sender_chat.as_ref(),
                allow_group_like_forward,
                allow_private_chat,
            ) {
                return Some(id);
            }
        }
        if let Some(id) = try_resolve_channel_chat_id(
            origin.sender_chat.as_ref(),
            allow_group_like_forward,
            allow_private_chat,
        )
        .or_else(|| {
            try_resolve_channel_chat_id(
                origin.chat.as_ref(),
                allow_group_like_forward,
                allow_private_chat,
            )
        }) {
            return Some(id);
        }
    }

    try_resolve_channel_chat_id(
        message.sender_chat.as_ref(),
        allow_group_like_forward,
        allow_private_chat,
    )
}

#[must_use]
pub fn build_channel_display_name(validation: &ChannelValidationResult) -> String {
    if validation
        .chat_type
        .as_deref()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("private"))
    {
        return "Чат з ботом".to_string();
    }
    if let Some(title) = validation
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return title.to_string();
    }
    if let Some(username) = validation
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("@{}", username.trim_start_matches('@'));
    }
    validation
        .chat_id
        .clone()
        .unwrap_or_else(|| "chat".to_string())
}

pub(super) const RESUME_ACCESS_DENIED: &str = "Не вдалося підтвердити доступ. Перевірте свої права адміністратора та право бота публікувати в чаті. Надсилання залишається на паузі.";

pub(super) async fn can_resume_chat(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: &str,
    owner_id: i64,
) -> bool {
    let bot_ok = validate_channel_access(state, ports, config, chat_id, false)
        .await
        .is_ok_and(|r| r.success && r.chat_id.as_deref() == Some(chat_id));
    bot_ok
        && ports
            .telegram
            .get_chat_member(&config.bot.bot_token, chat_id, owner_id)
            .await
            .is_ok_and(|r| {
                r.success && matches!(r.status.as_deref(), Some("administrator" | "creator"))
            })
}

pub async fn validate_channel_access(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    channel_input: &str,
    allow_private_chat: bool,
) -> BotResult<ChannelValidationResult> {
    // Private setup passes the exact Telegram user ID, never a shorthand
    // channel number. Do not try -100<id> if the private lookup fails.
    if allow_private_chat {
        let id = channel_input.trim();
        let chat = ports.telegram.get_chat(&config.bot.bot_token, id).await?;
        if chat.success
            && chat.chat_id.as_deref() == Some(id)
            && chat
                .chat_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("private"))
        {
            return Ok(ChannelValidationResult::ok(
                id.to_owned(),
                chat.title,
                chat.username,
                chat.chat_type,
            ));
        }
        return Ok(ChannelValidationResult::failed(
            "Не вдалося підтвердити особистий чат. Спробуйте ще раз.",
        ));
    }
    let candidates = build_chat_lookup_candidates(channel_input);
    let mut chat_info = dtek_core::models::TelegramChatInfo {
        success: false,
        error_text: Some("getChat failed.".to_string()),
        ..dtek_core::models::TelegramChatInfo::default()
    };

    for candidate in &candidates {
        let candidate_info = ports
            .telegram
            .get_chat(&config.bot.bot_token, candidate)
            .await?;
        if candidate_info.success
            && candidate_info
                .chat_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
        {
            chat_info = candidate_info;
            break;
        }
        if chat_info
            .error_text
            .as_deref()
            .is_none_or(|e| e.trim().is_empty() || e.eq_ignore_ascii_case("getChat failed."))
        {
            chat_info = candidate_info;
        }
    }

    let Some(resolved_chat_id) = chat_info
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        let hint = if channel_input.trim().parse::<i64>().is_ok_and(|n| n > 0) {
            " Для supergroup спробуйте chat_id з префіксом -100."
        } else {
            ""
        };
        let err = format!(
            "{}{hint}",
            chat_info.error_text.as_deref().unwrap_or("getChat failed.")
        );
        return Ok(ChannelValidationResult::failed(err));
    };

    if !chat_info.success {
        return Ok(ChannelValidationResult::failed(
            chat_info
                .error_text
                .unwrap_or_else(|| "getChat failed.".into()),
        ));
    }

    let chat_type_lower = chat_info
        .chat_type
        .as_deref()
        .map(|t| t.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let is_channel = chat_type_lower == "channel";
    let is_group_like = matches!(
        chat_type_lower.as_str(),
        "supergroup" | "group" | "private_group" | "private_supergroup"
    );
    if !is_channel && !is_group_like {
        return Ok(ChannelValidationResult::failed(
            "Підтримуються канали та групові чати.",
        ));
    }

    let Some(bot_user_id) = ensure_bot_user_id(state, ports, config).await else {
        return Ok(ChannelValidationResult::failed(
            "Не вдалося визначити id бота через getMe.",
        ));
    };

    let member = ports
        .telegram
        .get_chat_member(&config.bot.bot_token, &resolved_chat_id, bot_user_id)
        .await?;
    if !member.success {
        return Ok(ChannelValidationResult::failed(
            member
                .error_text
                .unwrap_or_else(|| "getChatMember failed.".into()),
        ));
    }

    let status = member
        .status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let is_admin = matches!(status.as_str(), "administrator" | "creator");
    let is_group_member = matches!(status.as_str(), "member" | "administrator" | "creator");

    if is_channel && !is_admin {
        return Ok(ChannelValidationResult::failed(
            "Для каналу бот має бути адміністратором. Додайте його адміністратором і повторіть.",
        ));
    }
    if is_channel && status == "administrator" && member.can_post_messages != Some(true) {
        return Ok(ChannelValidationResult::failed(
            "Надайте боту право публікувати повідомлення в каналі й повторіть перевірку.",
        ));
    }
    if is_group_like && !is_group_member {
        return Ok(ChannelValidationResult::failed(
            "Бота не знайдено у групі або він не може писати. Додайте бота в групу і повторіть.",
        ));
    }

    Ok(ChannelValidationResult::ok(
        resolved_chat_id,
        chat_info.title,
        chat_info.username,
        chat_info.chat_type,
    ))
}

// ── Atomic Publication Save Helper ───────────────────────────────────────────

/// Saves a subscription (and optional Data API binding) atomically via
/// `ports.state_store.save_publication_state`, removing the user's setup session on commit
/// and rolling back memory completely if persistence fails.
pub async fn save_publication_state_atomic(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    subscription: ChannelSubscriptionState,
    binding: Option<&BotDataApiBinding>,
    session_user_id: i64,
    mark_pending_receipt: bool,
) -> BotResult<Option<BotDataApiBinding>> {
    let db_path = config.state_db_path();
    let sub_id = subscription.subscription_id.clone();
    let session_key = session_user_id.to_string();

    let save_lock = state.borrow().state_save_lock();
    let _save_guard = save_lock.lock().await;

    let saved_sub = subscription.clone();
    let (previous_sub, previous_session, snapshot, receipt_keys) = {
        let mut s = state.borrow_mut();
        let prev_sub = s.persistent.subscriptions.get(&sub_id).cloned();
        let prev_session = s.persistent.setup_sessions.get(&session_key).cloned();
        if mark_pending_receipt {
            s.mark_pending_webapp_submission_accepted();
        }
        s.persistent
            .subscriptions
            .insert(sub_id.clone(), subscription);
        s.persistent.setup_sessions.remove(&session_key);
        let keys: Vec<String> = s
            .persistent
            .pending_web_app_receipts
            .keys()
            .cloned()
            .collect();
        s.state_dirty = false;
        let snap = s.persistent.clone();
        (prev_sub, prev_session, snap, keys)
    };

    match ports
        .state_store
        .save_publication_state(&db_path, &snapshot, binding)
        .await
    {
        Ok(saved_binding) => {
            let mut routing_opt = {
                let mut s = state.borrow_mut();
                for key in receipt_keys {
                    s.persistent.pending_web_app_receipts.remove(&key);
                }
                if let Some(ref b) = saved_binding {
                    s.data_api_saved_bindings.insert(sub_id, b.clone());
                    s.publish_routing_snapshot();
                }
                s.check_schedule.mark_state_saved(std::time::Instant::now());
                s.publish_snapshot();
                saved_binding
                    .is_some()
                    .then(|| crate::data_api::DataApiRoutingState::from_runtime(&s, config))
            };
            if let Some(ref mut routing) = routing_opt {
                if crate::data_api::try_activate_new_publications(
                    &db_path,
                    config,
                    routing,
                    std::slice::from_ref(&saved_sub),
                    ports.data_api_store.as_ref(),
                    None,
                    Utc::now(),
                )
                .await
                .unwrap_or(0)
                    > 0
                {
                    routing.apply_to_runtime(&mut state.borrow_mut());
                }
            }
            Ok(saved_binding)
        }
        Err(err) => {
            let mut s = state.borrow_mut();
            if mark_pending_receipt {
                s.discard_pending_webapp_submission_accepted();
            }
            match previous_sub {
                Some(prev) => {
                    s.persistent.subscriptions.insert(sub_id, prev);
                }
                None => {
                    s.persistent.subscriptions.remove(&sub_id);
                }
            }
            match previous_session {
                Some(prev) => {
                    s.persistent.setup_sessions.insert(session_key, prev);
                }
                None => {
                    s.persistent.setup_sessions.remove(&session_key);
                }
            }
            s.state_dirty = true;
            s.publish_snapshot();
            Err(err)
        }
    }
}

// ── Image Template Helpers ───────────────────────────────────────────────────

#[must_use]
pub fn normalize_image_template_id(id: Option<&str>) -> String {
    match id.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("numeric") => "numeric",
        Some("intervals") => "intervals",
        Some("custom") => "custom",
        Some("minimal") => "minimal",
        Some("dark") => "dark",
        Some("contrast") => "contrast",
        Some("compact") => "compact",
        Some("bolt") => "bolt",
        Some("clean") => "clean",
        Some("timeline") => "timeline",
        Some("agenda") => "agenda",
        Some("radial" | "splitday") => "radial",
        Some("mosaic") => "mosaic",
        _ => "standard",
    }
    .to_string()
}

#[must_use]
pub fn image_template_label(id: Option<&str>) -> &'static str {
    match normalize_image_template_id(id).as_str() {
        "numeric" => "Kyiv Digital: групи колонками",
        "intervals" => "Kyiv Digital: інтервали відключень",
        "custom" => "Власний HTML-шаблон",
        "minimal" => "Світлий мінімалізм",
        "dark" => "Темний",
        "contrast" => "Високий контраст",
        "compact" => "Компактна таблиця",
        "bolt" => "Стиль ДТЕК",
        "clean" => "Шкала доби з інтервалами",
        "timeline" => "Часові смуги",
        "agenda" => "Список інтервалів",
        "radial" => "Радіальний графік",
        "mosaic" => "Мозаїка годин",
        _ => "Kyiv Digital (стандартний)",
    }
}

// ── WebApp Launch URL Builders (`TelegramWebAppLaunchUrl.cs`) ────────────────

fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn sibling_webapp_page(setup_url: &str, page: &str) -> Result<Url, BotLogicError> {
    let mut parsed = Url::parse(setup_url.trim())
        .map_err(|_| BotLogicError::Configuration("Invalid SetupWebAppUrl".into()))?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(BotLogicError::Configuration(
            "A valid HTTPS Web App URL is required.".into(),
        ));
    }
    let current_path = parsed.path().to_string();
    let dir = match current_path.rfind('/') {
        Some(idx) if current_path[idx + 1..].contains('.') => &current_path[..=idx],
        _ => current_path.as_str(),
    };
    let new_path = format!("{}/{page}", dir.trim_end_matches('/'));
    parsed.set_path(&new_path);
    Ok(parsed)
}

pub fn webapp_url_for_settings(setup_url: &str, subscription_id: &str) -> BotResult<String> {
    let mut url = sibling_webapp_page(setup_url, "post-settings.html")?;
    let query = format!("subscriptionId={}", encode_uri_component(subscription_id));
    url.set_query(Some(&query));
    url.set_fragment(None);
    Ok(url.into())
}

pub fn webapp_url_for_template_editor(
    setup_url: &str,
    regional: bool,
    grant: &str,
) -> BotResult<String> {
    let trimmed_grant = grant.trim();
    if trimmed_grant.is_empty() {
        return Err(BotLogicError::InvalidInput(
            "Template editor grant is required.".into(),
        ));
    }
    let mut url = sibling_webapp_page(setup_url, "template-editor.html")?;
    url.set_query(Some(if regional {
        "scope=region"
    } else {
        "scope=address"
    }));
    url.set_fragment(Some(&format!("grant={}", encode_uri_component(trimmed_grant))));
    Ok(url.into())
}

pub fn webapp_url_with_fragment_value(url_str: &str, name: &str, value: &str) -> BotResult<String> {
    let mut url = Url::parse(url_str)
        .map_err(|_| BotLogicError::InvalidInput("Invalid WebApp URL".into()))?;
    let prefix = format!("{}=", name.to_ascii_lowercase());
    let mut parts: Vec<String> = url
        .fragment()
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty() && !p.to_ascii_lowercase().starts_with(&prefix))
        .map(str::to_string)
        .collect();
    let encoded_val = encode_uri_component(value);
    parts.push(format!("{name}={encoded_val}"));
    url.set_fragment(Some(&parts.join("&")));
    Ok(url.into())
}

pub fn webapp_url_with_query_flag(url_str: &str, key: &str, enabled: bool) -> BotResult<String> {
    let mut url = Url::parse(url_str)
        .map_err(|_| BotLogicError::InvalidInput("Invalid WebApp URL".into()))?;
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case(key))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = url.query_pairs_mut();
        qp.clear();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
        if enabled {
            qp.append_pair(key, "1");
        }
    }
    if url.query().is_some_and(str::is_empty) {
        url.set_query(None);
    }
    Ok(url.into())
}

pub fn webapp_url_build(
    raw_url: &str,
    bot_token: &str,
    user_id: i64,
    subscription_id: Option<&str>,
    launch_id: Option<&str>,
    now_utc: DateTime<Utc>,
) -> BotResult<String> {
    let mut url = Url::parse(raw_url.trim()).map_err(|_| {
        BotLogicError::InvalidInput("A valid HTTPS Web App URL is required.".into())
    })?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err(BotLogicError::InvalidInput(
            "A valid HTTPS Web App URL is required.".into(),
        ));
    }
    let token =
        TelegramWebAppLaunchToken::issue(bot_token, user_id, subscription_id, now_utc, launch_id)
            .map_err(|e| BotLogicError::InvalidInput(e.to_string()))?;

    let mut parts: Vec<String> = url
        .fragment()
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty() && !p.to_ascii_lowercase().starts_with("launch="))
        .map(str::to_string)
        .collect();
    parts.push(format!("launch={token}"));
    url.set_fragment(Some(&parts.join("&")));
    Ok(url.into())
}

/// Checks whether `session` represents a brand-new WebApp setup (not editing or binding).
#[must_use]
pub fn is_new_webapp_setup(session: &SetupSessionState) -> bool {
    super::webapp::is_new_webapp_setup(session)
}

/// Resolves the setup WebApp launch button text (`SettingsNavigation.cs:7-13`).
#[must_use]
pub fn resolve_setup_webapp_button_text(
    session: &SetupSessionState,
    config: &BotRuntimeConfig,
) -> String {
    let configured = config.bot.setup_web_app_button_text.trim();
    if configured.is_empty() || configured == "Вказати адресу" {
        if is_new_webapp_setup(session) {
            "✨ Відкрити майстер".to_string()
        } else {
            "📍 Обрати адресу".to_string()
        }
    } else {
        configured.to_string()
    }
}

/// Returns `true` if `session.street` is missing (accounting for Data API optional-street settlements).
#[must_use]
pub fn is_setup_street_missing(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
) -> bool {
    match &session.street {
        None => true,
        Some(street) if street.trim().is_empty() => {
            let allows_empty_street = street.is_empty()
                && session
                    .region_id
                    .as_deref()
                    .is_some_and(|r| uses_data_api(ports, config, r) && requires_city(config, r))
                && session.city.as_deref().is_some_and(|c| !c.trim().is_empty())
                && (session.house.as_deref().is_some_and(|h| !h.trim().is_empty())
                    || session.street_catalog.iter().any(String::is_empty));
            !allows_empty_street
        }
        Some(_) => false,
    }
}

/// Delivery sound preferences never change a caption or a rendered photo.
#[must_use]
pub fn post_appearance_look_equal(
    previous: Option<&PostAppearanceSettings>,
    current: Option<&PostAppearanceSettings>,
) -> bool {
    let mut a = previous.cloned().unwrap_or_default();
    let mut b = current.cloned().unwrap_or_default();
    let defaults = PostAppearanceSettings::default();
    for settings in [&mut a, &mut b] {
        settings.emergency_sound_enabled = defaults.emergency_sound_enabled;
        settings.emergency_delete_minutes = 0;
        settings.quiet_hours_enabled = defaults.quiet_hours_enabled;
        settings.quiet_hours_start = defaults.quiet_hours_start;
        settings.quiet_hours_end = defaults.quiet_hours_end;
        settings.quiet_hours_ranges.clear();
    }
    a == b
}

/// Helper to read a trimmed string property from a JSON object.
#[must_use]
pub fn try_read_json_str(node: &Value, prop: &str) -> Option<String> {
    node.as_object()?
        .get(prop)?
        .as_str()
        .map(|s| s.trim().to_string())
}

/// Helper to read a boolean property (or string `"true"`/`"false"`) from a JSON object.
#[must_use]
pub fn try_read_json_bool(node: &Value, prop: &str) -> bool {
    let Some(val) = node.as_object().and_then(|o| o.get(prop)) else {
        return false;
    };
    if let Some(b) = val.as_bool() {
        return b;
    }
    if let Some(s) = val.as_str() {
        return s.trim().eq_ignore_ascii_case("true");
    }
    false
}

/// Computes target day epochs (today and tomorrow) present in a schedule JSON object.
#[must_use]
pub fn resolve_target_day_epochs_in_schedule(
    schedule: &Value,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Vec<i64> {
    let Some(data) = schedule
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let today = now_utc.with_timezone(&tz).date_naive();
    let tomorrow = today.succ_opt();
    let mut epochs: Vec<i64> = data
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .filter(|&epoch| {
            DateTime::<Utc>::from_timestamp(epoch, 0)
                .map(|dt| dt.with_timezone(&tz).date_naive())
                .is_some_and(|d| d == today || Some(d) == tomorrow)
        })
        .collect();
    epochs.sort_unstable();
    epochs
}

/// Returns `true` if `day` JSON object has all 24 valid hourly state strings for `group`.
#[must_use]
pub fn has_hourly_graph(day: &Value, group: &str) -> bool {
    let Some(hours) = day
        .as_object()
        .and_then(|d| d.get(group))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if hours.len() != 24 {
        return false;
    }
    for h in 1..=24 {
        let Some(val) = hours.get(&h.to_string()).and_then(Value::as_str) else {
            return false;
        };
        if !matches!(
            val,
            "yes" | "no" | "maybe" | "first" | "second" | "mfirst" | "msecond"
        ) {
            return false;
        }
    }
    true
}

/// Formats `day_epoch` for a Ukrainian date line (`dd.MM.yyyy`).
#[must_use]
pub fn format_epoch_dd_mm_yyyy(day_epoch: i64, tz: Tz) -> String {
    DateTime::<Utc>::from_timestamp(day_epoch, 0)
        .map(|dt| {
            let local = dt.with_timezone(&tz).date_naive();
            format!(
                "{:02}.{:02}.{:04}",
                local.day(),
                local.month(),
                local.year()
            )
        })
        .unwrap_or_default()
}
