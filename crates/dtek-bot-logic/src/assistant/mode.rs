//! GPT assistant mode lifecycle, control buttons, `/ask`/`/gpt`/`/newchat`/`/resetgpt`,
//! availability validation, question normalization, `@all` admin scope guard,
//! and periodic 4-second typing indicator heartbeat.
//!
//! Ported from `AssistantMode.cs`, `AssistantRequests.cs`, `AssistantTyping.cs`,
//! `AssistantTypingIndicator.cs`, and `HostedService.cs` (lines 9673–9852).

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

use dtek_ai::power_mcp::{needs_manual_controls, UNAVAILABLE_REPLY};
use dtek_ai::AssistantReplyEvidence;
use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressChoice, AssistantAddressChoices,
    AssistantAddressReply, BotPersistentState,
};

use crate::assistant::{
    help::{schedule_actions, schedule_count, try_handle_local_assistant_help},
    proposals::deliver_assistant_reply,
    send_private_text_safe, AssistantRuntime,
};
use crate::error::BotResult;
use crate::outage_text::build_manual_group_label;
use crate::parsing::{
    extract_assistant_question_scope, sanitize_for_telegram_html, ASSISTANT_EXIT_BUTTON,
    ASSISTANT_NEW_CHAT_BUTTON, MAIN_MENU_ASSISTANT_BUTTON,
};
use crate::ports::{
    AssistantQueryRequest, BotPorts, BotRuntimeConfig, FunnelStage, InlineButton, SendLane,
    TelegramPort,
};
use crate::state::BotRuntimeState;

/// Telegram typing action refresh interval matching `AssistantTypingIndicator.cs:19`.
pub const ASSISTANT_TYPING_INTERVAL: Duration = Duration::from_secs(4);

const ADDRESS_BUTTON: &str = "📍 За адресою";
const GROUP_BUTTON: &str = "🔢 За групою";

#[derive(Clone, Copy)]
pub(super) enum TrackingKind {
    Address,
    Group,
}

impl TrackingKind {
    fn button(text: &str) -> Option<Self> {
        match text {
            ADDRESS_BUTTON => Some(Self::Address),
            GROUP_BUTTON => Some(Self::Group),
            _ => None,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Address => "Напишіть місто, вулицю й номер будинку.\nНаприклад, Київ, Хрещатик, 15.\n\nПеред підключенням перевіримо адресу й групу.",
            Self::Group => "Напишіть місто або область і номер групи.\nНаприклад, Київ, 8.1.\n\nЯкщо не знаєте групу, виберіть «📍 За адресою».",
        }
    }

    fn is_detail(self, text: &str) -> bool {
        let lower = text.to_lowercase();
        if lower.contains(['?', ':'])
            || lower.split(|c: char| !c.is_alphabetic()).any(|w| {
                matches!(
                    w,
                    "коли"
                        | "когда"
                        | "як"
                        | "який"
                        | "що"
                        | "чому"
                        | "де"
                        | "сьогодні"
                        | "вчора"
                        | "завтра"
                        | "сегодня"
                        | "покажи"
                        | "перевір"
                        | "чи"
                        | "нагадай"
                )
            })
        {
            return false;
        }
        let mut numbers = lower
            .split(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
            .map(|n| n.trim_matches(['.', ',']))
            .filter(|n| !n.is_empty());
        match self {
            Self::Group => {
                numbers.any(|n| crate::parsing::try_normalize_manual_group_key(n).is_some())
            }
            Self::Address => {
                (numbers.next().is_some() && lower.chars().any(char::is_alphabetic))
                    || super::selection::place_fragment(&lower)
            }
        }
    }

    fn with_details(self, text: &str) -> String {
        match self {
            Self::Address => format!("Додай адресу: {text}"),
            Self::Group => format!("Додай групу: {text}"),
        }
    }
}

/// Route concrete setup requests before the command classifier can discard
/// the address or group. Generic navigation and help still use their own path.
pub(super) fn tracking_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    if !text.chars().any(|c| c.is_ascii_digit()) {
        return [
            "додай адресу",
            "підключи адресу",
            "добавь адрес",
            "подключи адрес",
        ]
        .iter()
        .filter_map(|prefix| lower.strip_prefix(prefix))
        .filter(|rest| rest.starts_with([' ', ':']))
        .any(|rest| super::selection::place_fragment(rest.trim_start_matches([' ', ':'])));
    }
    let mut words = lower.split(|c: char| !c.is_alphabetic());
    let setup = words.any(|w| {
        matches!(
            w,
            "додай"
                | "додати"
                | "підключи"
                | "підключити"
                | "відстежуй"
                | "відстежувати"
                | "відслідковувати"
                | "підпиши"
                | "підписатися"
                | "добавь"
                | "добавить"
                | "подключи"
                | "подключить"
                | "подпиши"
                | "отслеживать"
        )
    });
    setup
        && ([
            "адрес",
            "груп",
            "черг",
            "очеред",
            "графік",
            "график",
            "вул.",
            "вулиц",
            "улиц",
        ]
        .iter()
        .any(|w| lower.contains(w))
            || crate::assistant::contains_address_street_marker(&lower))
}

const RESET_NOTICE: &str = "Контекст скинуто. Помічник більше не враховує попередні запитання та вибір адреси. Повідомлення в Telegram і ваші підписки збережено. Скидання не видаляє журнали.";

/// Outcome of entering assistant mode or pressing an assistant reply-keyboard button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantControlOutcome {
    /// Input was not an assistant control button.
    NotHandled,
    /// Assistant control or mode transition completed.
    Handled,
    /// Caller should restore the main menu keyboard (optionally displaying `notice`).
    ReturnToMainMenu { notice: Option<String> },
}

/// RAII guard maintaining Telegram's `"typing"` chat action while awaiting `ask_assistant`.
pub struct AssistantTypingGuard {
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl AssistantTypingGuard {
    /// Stops the background typing loop cleanly and awaits its termination.
    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for AssistantTypingGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Starts a background `"typing"` indicator loop firing immediately and every 4 seconds.
#[must_use]
pub fn start_assistant_typing(
    telegram: Arc<dyn TelegramPort>,
    bot_token: String,
    chat_id: i64,
    parent_cancel: CancellationToken,
) -> AssistantTypingGuard {
    start_assistant_typing_with_interval(
        telegram,
        bot_token,
        chat_id,
        parent_cancel,
        ASSISTANT_TYPING_INTERVAL,
    )
}

#[must_use]
pub(crate) fn start_assistant_typing_with_interval(
    telegram: Arc<dyn TelegramPort>,
    bot_token: String,
    chat_id: i64,
    parent_cancel: CancellationToken,
    interval: Duration,
) -> AssistantTypingGuard {
    let cancel = parent_cancel.child_token();
    let loop_cancel = cancel.clone();
    let tick_period = interval.max(Duration::from_millis(10));

    let handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(tick_period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = loop_cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if loop_cancel.is_cancelled() {
                        break;
                    }
                    if telegram.send_chat_action(&bot_token, chat_id, "typing").await.is_err() {
                        debug!("Assistant typing action unavailable");
                    }
                }
            }
        }
    });

    AssistantTypingGuard {
        cancel,
        handle: Some(handle),
    }
}

/// Checks whether core OpenAI configuration is enabled and populated.
#[must_use]
pub fn resolve_openai_availability_issue(
    options: &TelegramChannelOutageBotOptions,
) -> Option<&'static str> {
    if !options.open_ai_enabled {
        return Some(
            "GPT-помічник вимкнений (OpenAiEnabled=false). Увімкніть OpenAI в конфігурації.",
        );
    }
    if options.open_ai_api_key.trim().is_empty() {
        return Some("GPT-помічник не налаштований: заповніть OpenAiApiKey.");
    }
    if options.open_ai_model.trim().is_empty() {
        return Some("GPT-помічник не налаштований: заповніть OpenAiModel.");
    }
    if options.open_ai_chat_completions_url.trim().is_empty() {
        return Some("GPT-помічник не налаштований: заповніть OpenAiChatCompletionsUrl.");
    }
    None
}

/// Checks whether the user-facing GPT assistant is enabled and properly configured.
#[must_use]
pub fn resolve_assistant_availability_issue(
    options: &TelegramChannelOutageBotOptions,
) -> Option<&'static str> {
    if resolve_openai_availability_issue(options).is_some() || !options.open_ai_assistant_enabled {
        return Some(UNAVAILABLE_REPLY);
    }
    None
}

/// Trims and bounds a user question to `clamp(max_input_chars, 80, 4000)` Unicode scalars.
#[must_use]
pub fn normalize_assistant_question(raw_question: &str, max_input_chars: i32) -> String {
    let normalized = raw_question.trim();
    if normalized.is_empty() {
        return String::new();
    }
    let max_len = max_input_chars.clamp(80, 4000) as usize;
    if normalized.chars().count() <= max_len {
        return normalized.to_string();
    }
    normalized.chars().take(max_len).collect()
}

/// Strips optional markdown fences/quotes and bounds AI text safely on Unicode char boundaries.
#[must_use]
pub fn normalize_ai_notification_text(value: Option<&str>, max_length: usize) -> Option<String> {
    let mut text = value?.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(inner) = text.strip_prefix("```").and_then(|s| s.strip_suffix("```")) {
        if !inner.is_empty() {
            text = inner.trim();
        }
    }
    if let Some(inner) = text.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        text = inner.trim();
    }
    let safe_max = max_length.clamp(80, 3900);
    let truncated: String = if text.chars().count() > safe_max {
        text.chars()
            .take(safe_max)
            .collect::<String>()
            .trim_end()
            .to_string()
    } else {
        text.to_string()
    };
    (!truncated.trim().is_empty()).then_some(truncated)
}

/// Builds the Ukrainian introduction message shown upon entering GPT assistant mode.
#[must_use]
pub fn build_assistant_intro_text(is_admin: bool) -> String {
    assistant_intro(is_admin, false)
}

const LOG_NOTICE: &str = "Увімкнено запис запитів і відповідей для діагностики.";

fn assistant_intro(is_admin: bool, full_text: bool) -> String {
    let mut lines = vec![
        "Перевірте графік або підключіть сповіщення про відключення.",
        "Наприклад, «Додай групу 8.1 у Києві» або «Коли наступне відключення?»",
        "",
        "Графік показує план оператора. Бот не вимірює наявність світла.",
        "Запити можуть обробляти сторонні сервіси. Не надсилайте паролі, коди чи номери особових рахунків.",
    ];
    if full_text {
        lines.push(LOG_NOTICE);
    }
    if is_admin {
        lines.push("Адміністратору доступна діагностика підключень і надсилання графіків.");
    }
    lines.join("\n")
}

/// Summarizes a user's subscriptions for the `AssistantQueryRequest` context payload.
#[must_use]
pub fn build_user_subscriptions_summary(
    state: &BotPersistentState,
    user_id: i64,
    max_subscriptions: usize,
) -> String {
    let mut owned: Vec<_> = state
        .subscriptions
        .values()
        .filter(|s| s.owner_user_id == user_id)
        .collect();
    owned.sort_by(|a, b| {
        a.created_at_utc
            .cmp(&b.created_at_utc)
            .then_with(|| a.subscription_id.cmp(&b.subscription_id))
    });
    if owned.is_empty() {
        return String::new();
    }
    let limit = max_subscriptions.clamp(1, 30);
    let mut out = String::new();
    for sub in owned.into_iter().take(limit) {
        let group = sub
            .manual_group_key
            .as_deref()
            .or(sub.group_key.as_deref())
            .map(build_manual_group_label)
            .unwrap_or_else(|| "невідома".to_string());
        let status = if sub.enabled { "active" } else { "paused" };
        let _ = writeln!(
            out,
            "- id={} | region={} | {} | {} | status={}",
            sub.subscription_id, sub.region_id, sub.address_label, group, status
        );
    }
    out.trim_end().to_string()
}

/// Use only structured, user-owned addresses. A group override on a real
/// house does not turn that house into a group-only subscription.
pub(super) fn address_hints(
    state: &BotPersistentState,
    config: &BotRuntimeConfig,
    user_id: i64,
    chat_id: i64,
    include_all_users_context: bool,
) -> Vec<AssistantAddressCandidate> {
    use crate::fingerprints::data_api_settlement;
    use dtek_core::regions::source_id_for_region;
    use dtek_core::text::normalize_search_text;

    if user_id <= 0 || chat_id != user_id || include_all_users_context {
        return Vec::new();
    }
    let mut owned: Vec<_> = state
        .subscriptions
        .values()
        .filter(|s| {
            s.owner_user_id == user_id
                && s.enabled
                && !s.is_all_groups_subscription
                && !s.is_group_only()
        })
        .collect();
    owned.sort_by(|a, b| {
        b.updated_at_utc
            .cmp(&a.updated_at_utc)
            .then_with(|| a.subscription_id.cmp(&b.subscription_id))
    });
    let mut seen = std::collections::HashSet::new();
    owned
        .into_iter()
        .filter_map(|s| {
            let source = source_id_for_region(&s.region_id)?;
            let address = AssistantAddressCandidate {
                source_id: source.to_owned(),
                settlement: data_api_settlement(&s.region_id, s.city.trim()).to_owned(),
                street: s.street.trim().to_owned(),
                building: s.house.trim().to_owned(),
            };
            super::resolve_assistant_address_region(&address, config)?;
            let key = (
                source,
                normalize_search_text(&address.settlement),
                normalize_search_text(&address.street),
                normalize_search_text(&address.building),
            );
            seen.insert(key).then_some(address)
        })
        .take(30)
        .collect()
}

pub(super) fn group_hints(
    state: &BotPersistentState,
    config: &BotRuntimeConfig,
    user_id: i64,
    chat_id: i64,
    all_users: bool,
) -> Vec<dtek_core::models::AssistantGroupCandidate> {
    if user_id <= 0 || user_id != chat_id || all_users {
        return Vec::new();
    }
    let mut groups = Vec::new();
    for sub in state
        .subscriptions
        .values()
        .filter(|s| s.enabled && s.owner_user_id == user_id && s.is_group_only())
    {
        let (Some(source), Some(group)) = (
            dtek_core::regions::source_id_for_region(&sub.region_id),
            sub.manual_group_key
                .as_deref()
                .and_then(crate::parsing::try_normalize_manual_group_key),
        ) else {
            continue;
        };
        let hint = dtek_core::models::AssistantGroupCandidate {
            source_id: source.to_owned(),
            group,
        };
        if super::resolve_assistant_group_region(&hint, config).is_some() && !groups.contains(&hint)
        {
            groups.push(hint);
        }
        if groups.len() == 30 {
            break;
        }
    }
    groups.sort_by(|a, b| (&a.source_id, &a.group).cmp(&(&b.source_id, &b.group)));
    groups
}

/// Sends tracking choices and conversation controls in two rows.
pub(crate) async fn send_assistant_keyboard(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<bool> {
    let buttons = vec![
        ADDRESS_BUTTON.to_string(),
        GROUP_BUTTON.to_string(),
        ASSISTANT_NEW_CHAT_BUTTON.to_string(),
        ASSISTANT_EXIT_BUTTON.to_string(),
    ];
    let res = ports
        .telegram
        .send_reply_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            &buttons,
            false,
            SendLane::Interactive,
        )
        .await?;
    if res.success {
        return Ok(true);
    }
    let _ = send_private_text_safe(
        ports,
        config,
        chat_id,
        "Не вдалося відкрити помічника. Спробуйте натиснути його кнопку ще раз.",
    )
    .await;
    Ok(false)
}

/// Enters GPT assistant mode: validates availability, delivers assistant keyboard, retires
/// conflicting setup/broadcast/post-appearance flows, and enables `assistant_mode_enabled`.
pub async fn enter_assistant_mode(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
) -> BotResult<AssistantControlOutcome> {
    if resolve_assistant_availability_issue(&config.bot).is_some() {
        return Ok(AssistantControlOutcome::ReturnToMainMenu {
            notice: Some(
                "GPT зараз недоступний. Графіки та сповіщення працюють.\n\n/schedule — переглянути графік або змінити сповіщення\n/add — додати графік\n/help — довідка".into(),
            ),
        });
    }

    let mut intro = assistant_intro(
        config.is_admin(user_id),
        config.bot.assistant_full_text_log_enabled,
    );
    if ports.assistant.voice_enabled() {
        intro.push_str("\n🎙 Можна надіслати голосове до 60 секунд.");
    }
    activate_assistant(state, ports, config, chat_id, user_id, &intro).await?;
    Ok(AssistantControlOutcome::Handled)
}

async fn activate_assistant(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    message: &str,
) -> BotResult<bool> {
    if !send_assistant_keyboard(ports, config, chat_id, message).await? {
        return Ok(false);
    }

    // Retire conflicting flows only after Telegram accepted the replacement keyboard.
    let _ = ports
        .ops_store
        .cancel_owner_post_appearance_launches(&config.state_db_path(), user_id)
        .await;

    {
        let mut st = state.borrow_mut();
        st.pending_admin_broadcasts.remove(&user_id);
        if st
            .persistent
            .setup_sessions
            .remove(&user_id.to_string())
            .is_some()
        {
            st.state_dirty = true;
        }
        st.set_assistant_mode_enabled(user_id, true);
        st.publish_snapshot();
    }

    Ok(true)
}

/// Leaves assistant mode before navigating to another section; clears proposals and cancels in-flight requests.
/// Returns `true` if the user was previously in assistant mode (so caller can restore main menu keyboard).
pub async fn leave_assistant_mode_for_navigation(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    user_id: i64,
) -> BotResult<bool> {
    {
        let mut rt = assistant.borrow_mut();
        rt.clear_proposals(user_id);
        rt.cancel_user_in_flight(user_id);
    }
    ports.assistant.cancel_user_requests(user_id);

    let was_enabled = {
        let mut st = state.borrow_mut();
        let enabled = st.is_assistant_mode_enabled(user_id);
        if enabled {
            st.set_assistant_mode_enabled(user_id, false);
            st.publish_snapshot();
        }
        enabled
    };
    Ok(was_enabled)
}

/// Resets the assistant conversation history (`/newchat`, `/resetgpt`).
pub async fn reset_assistant_conversation(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
) -> BotResult<()> {
    {
        let mut rt = assistant.borrow_mut();
        rt.clear_proposals(user_id);
        rt.cancel_user_in_flight(user_id);
    }
    ports.assistant.cancel_user_requests(user_id);
    ports
        .assistant
        .reset_conversation(user_id, &config.bot)
        .await?;

    let in_assistant_mode = state.borrow().is_assistant_mode_enabled(user_id);
    if in_assistant_mode {
        let _ = send_assistant_keyboard(ports, config, chat_id, RESET_NOTICE).await?;
    } else {
        let _ = send_private_text_safe(ports, config, chat_id, RESET_NOTICE).await?;
    }
    Ok(())
}

/// Handles the reply-keyboard assistant control buttons:
/// `🤖 GPT-помічник`, `🆕 Новий діалог`, `🏠 Головне меню`.
pub async fn try_handle_assistant_control(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    text: &str,
) -> BotResult<AssistantControlOutcome> {
    let trimmed = text.trim();
    if trimmed.to_lowercase() == MAIN_MENU_ASSISTANT_BUTTON.to_lowercase() {
        return enter_assistant_mode(state, ports, config, chat_id, user_id).await;
    }
    if trimmed.to_lowercase() == ASSISTANT_EXIT_BUTTON.to_lowercase() {
        let _ = leave_assistant_mode_for_navigation(state, assistant, ports, user_id).await?;
        return Ok(AssistantControlOutcome::ReturnToMainMenu { notice: None });
    }
    if let Some(kind) = TrackingKind::button(trimmed) {
        if user_id <= 0 || user_id != chat_id || !state.borrow().is_assistant_mode_enabled(user_id)
        {
            return Ok(AssistantControlOutcome::NotHandled);
        }
        if resolve_assistant_availability_issue(&config.bot).is_some() {
            return enter_assistant_mode(state, ports, config, chat_id, user_id).await;
        }
        // A fresh lookup should never inherit another house or a region
        // mentioned many messages ago. Store only the choice until the next turn.
        {
            let mut rt = assistant.borrow_mut();
            rt.clear_proposals(user_id);
            rt.cancel_user_in_flight(user_id);
        }
        ports.assistant.cancel_user_requests(user_id);
        ports
            .assistant
            .reset_conversation(user_id, &config.bot)
            .await?;
        if send_assistant_keyboard(ports, config, chat_id, kind.hint()).await? {
            let mut rt = assistant.borrow_mut();
            let now = chrono::Utc::now();
            rt.pending_tracking.retain(|_, (_, expiry)| *expiry > now);
            rt.pending_tracking
                .insert(user_id, (kind, now + chrono::Duration::minutes(10)));
        }
        return Ok(AssistantControlOutcome::Handled);
    }
    if trimmed.to_lowercase() != ASSISTANT_NEW_CHAT_BUTTON.to_lowercase() {
        return Ok(AssistantControlOutcome::NotHandled);
    }

    {
        let mut rt = assistant.borrow_mut();
        rt.clear_proposals(user_id);
        rt.cancel_user_in_flight(user_id);
    }
    ports.assistant.cancel_user_requests(user_id);
    ports
        .assistant
        .reset_conversation(user_id, &config.bot)
        .await?;

    let in_mode = state.borrow().is_assistant_mode_enabled(user_id);
    if !in_mode {
        return enter_assistant_mode(state, ports, config, chat_id, user_id).await;
    }
    let _ = send_assistant_keyboard(ports, config, chat_id, RESET_NOTICE).await?;
    Ok(AssistantControlOutcome::Handled)
}

/// Only a private assistant question. Never dispatch a transcript as a command,
/// keyboard event, administrative message or broadcast draft.
pub(crate) async fn handle_voice(
    ctx: crate::assistant::AssistantContext<'_>,
    user_id: i64,
    voice: &dtek_core::models::TelegramVoiceDto,
) -> BotResult<()> {
    let ports = ctx.ports;
    let config = ctx.config;
    let send = |text| send_private_text_safe(ports, config, user_id, text);
    if !ports.assistant.voice_enabled()
        || resolve_assistant_availability_issue(&config.bot).is_some()
    {
        send("Голосові зараз недоступні. Напишіть запит текстом.").await?;
        return Ok(());
    }
    if !(1..=60).contains(&voice.duration) || voice.file_size.is_some_and(|n| n > 2 * 1024 * 1024) {
        send("Голосове має бути до 60 секунд і до 2 МБ. Можна також написати запит.").await?;
        return Ok(());
    }
    if !ctx.state.borrow().is_assistant_mode_enabled(user_id) {
        let mut notice = String::from("🎙 Розпізнаю голосове…");
        if config.bot.assistant_full_text_log_enabled {
            notice.push('\n');
            notice.push_str(LOG_NOTICE);
        }
        if !activate_assistant(ctx.state, ports, config, user_id, user_id, &notice).await? {
            return Ok(());
        }
    }
    let (id, cancel) = ctx.assistant.borrow_mut().begin_user_request(user_id);
    let typing = start_assistant_typing(
        Arc::clone(&ports.telegram),
        config.bot.bot_token.clone(),
        user_id,
        cancel.clone(),
    );
    let work = async {
        let audio = ports
            .telegram
            .download_voice(&config.bot.bot_token, &voice.file_id)
            .await?;
        ports.assistant.transcribe_voice(&audio).await
    };
    let text = tokio::select! {
        biased;
        ()=cancel.cancelled()=>None,
        result=tokio::time::timeout(Duration::from_secs(22),work)=>result.ok().flatten()
    };
    typing.stop().await;
    ctx.assistant.borrow_mut().finish_user_request(user_id, id);
    if cancel.is_cancelled() || !ctx.state.borrow().is_assistant_mode_enabled(user_id) {
        return Ok(());
    }
    let Some(question) = text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('/') && !s.contains('@'))
    else {
        send("Не вдалося розпізнати голосове. Напишіть запит текстом.").await?;
        return Ok(());
    };
    handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(user_id, user_id, question),
    )
    .await?;
    Ok(())
}

/// Parameters for processing a user question via `handle_assistant_command`.
#[derive(Clone, Copy)]
pub struct AssistantCommandInput<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub raw_question: &'a str,
    pub is_implicit_request: bool,
    pub chosen_address: Option<&'a AssistantAddressCandidate>,
    pub offered_choices: Option<&'a [AssistantAddressChoice]>,
}

impl<'a> AssistantCommandInput<'a> {
    #[must_use]
    pub const fn simple(chat_id: i64, user_id: i64, raw_question: &'a str) -> Self {
        Self {
            chat_id,
            user_id,
            raw_question,
            is_implicit_request: false,
            chosen_address: None,
            offered_choices: None,
        }
    }
}

/// Handles `/ask [question]` and `/gpt [question]` slash commands.
pub async fn handle_ask_or_gpt_command(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    command_args: &str,
) -> BotResult<AssistantControlOutcome> {
    if command_args.trim().is_empty() {
        return enter_assistant_mode(state, ports, config, chat_id, user_id).await;
    }
    let ctx = crate::assistant::AssistantContext {
        state,
        assistant,
        ports,
        config,
    };
    let _ = handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(chat_id, user_id, command_args),
    )
    .await?;
    Ok(AssistantControlOutcome::Handled)
}

/// Processes a user question against the AI assistant with `@all` admin scope guard,
/// local help short-circuit, periodic typing heartbeat, HTML sanitization, and proposal/funnel delivery.
pub async fn handle_assistant_command(
    ctx: crate::assistant::AssistantContext<'_>,
    input: AssistantCommandInput<'_>,
) -> BotResult<bool> {
    let state = ctx.state;
    let assistant = ctx.assistant;
    let ports = ctx.ports;
    let config = ctx.config;
    let AssistantCommandInput {
        chat_id,
        user_id,
        raw_question,
        is_implicit_request,
        chosen_address,
        offered_choices,
    } = input;
    if user_id <= 0 || chat_id != user_id {
        if is_implicit_request {
            return Ok(false);
        }
        let _ = send_private_text_safe(
            ports,
            config,
            chat_id,
            "Помічник доступний у приватному чаті з ботом.",
        )
        .await?;
        return Ok(true);
    }
    let is_admin = config.is_admin(user_id);
    let normalized_question =
        normalize_assistant_question(raw_question, config.bot.open_ai_assistant_max_input_chars);
    let (question, include_all_users_context) =
        extract_assistant_question_scope(&normalized_question);

    if include_all_users_context && !is_admin {
        let _ = send_private_text_safe(
            ports,
            config,
            chat_id,
            "Загальна база доступна адміністратору. Я можу перевірити ваші адреси та публічні графіки — поставте питання без @all.",
        )
        .await?;
        return Ok(true);
    }

    if question.trim().is_empty() {
        if is_implicit_request {
            return Ok(false);
        }
        let intro = assistant_intro(is_admin, config.bot.assistant_full_text_log_enabled);
        let _ = send_private_text_safe(ports, config, chat_id, &intro).await?;
        return Ok(true);
    }

    assistant.borrow_mut().pending_detail.remove(&user_id);
    let explicit_setup = tracking_request(&question);
    let pending = assistant
        .borrow_mut()
        .pending_tracking
        .remove(&user_id)
        .filter(|(_, expiry)| {
            *expiry > chrono::Utc::now()
                && state.borrow().is_assistant_mode_enabled(user_id)
                && chosen_address.is_none()
                && offered_choices.is_none()
                && !include_all_users_context
                && !explicit_setup
        });
    if chosen_address.is_none()
        && offered_choices.is_none()
        && !include_all_users_context
        && !explicit_setup
        && try_handle_local_assistant_help(
            state, assistant, ports, config, chat_id, user_id, &question,
        )
        .await?
    {
        return Ok(true);
    }

    if chosen_address.is_none() && AssistantReplyEvidence::is_unrelated_task(&question) {
        return send_manual_controls(&ctx, chat_id, user_id, AssistantReplyEvidence::SCOPE_REPLY)
            .await;
    }

    if chosen_address.is_none() && AssistantReplyEvidence::is_changes_request(&question) {
        let text = recent_changes(
            &state.borrow().persistent,
            user_id,
            &question,
            chrono::Utc::now(),
        );
        return send_manual_controls(&ctx, chat_id, user_id, &text).await;
    }

    if let Some(issue) = resolve_assistant_availability_issue(&config.bot) {
        if is_implicit_request {
            return Ok(false);
        }
        return send_manual_controls(&ctx, chat_id, user_id, issue).await;
    }

    if config.bot.assistant_full_text_log_enabled
        && !state.borrow().is_assistant_mode_enabled(user_id)
    {
        let notice = format!("{LOG_NOTICE} Не надсилайте паролі або коди.");
        if !send_private_text_safe(ports, config, chat_id, &notice)
            .await?
            .success
        {
            return Ok(true);
        }
    }

    let (subscriptions_summary, address_hints, group_hints) = {
        let st = state.borrow();
        let max_subs = config
            .bot
            .open_ai_assistant_context_max_subscriptions
            .max(1) as usize;
        (
            build_user_subscriptions_summary(&st.persistent, user_id, max_subs),
            address_hints(
                &st.persistent,
                config,
                user_id,
                chat_id,
                include_all_users_context,
            ),
            group_hints(
                &st.persistent,
                config,
                user_id,
                chat_id,
                include_all_users_context,
            ),
        )
    };

    let effective_question = if include_all_users_context {
        format!("Загальний огляд сервісу: {question}")
    } else if let Some((kind, _)) = pending.filter(|(kind, _)| kind.is_detail(&question)) {
        normalize_assistant_question(
            &kind.with_details(&question),
            config.bot.open_ai_assistant_max_input_chars,
        )
    } else {
        question
    };

    let (req_id, req_token) = assistant.borrow_mut().begin_user_request(user_id);
    let typing_guard = start_assistant_typing(
        Arc::clone(&ports.telegram),
        config.bot.bot_token.clone(),
        chat_id,
        req_token.clone(),
    );

    let request = AssistantQueryRequest {
        user_id,
        chat_id,
        question: effective_question,
        is_admin,
        include_all_users_context,
        subscriptions_summary,
        address_hints,
        group_hints,
        chosen_address: chosen_address.cloned(),
    };

    let ask_future = ports.assistant.ask_assistant(request, &config.bot);
    let ai_result = tokio::select! {
        () = req_token.cancelled() => {
            typing_guard.stop().await;
            assistant.borrow_mut().finish_user_request(user_id, req_id);
            return Ok(true);
        }
        res = ask_future => res,
    };
    typing_guard.stop().await;
    assistant.borrow_mut().finish_user_request(user_id, req_id);

    let ai_reply = match ai_result {
        Ok(reply) => reply,
        Err(err) if err.is_cancelled() => return Ok(true),
        Err(_) => {
            debug!("Assistant ask_assistant failed");
            AssistantAddressReply {
                text: String::new(),
                address: None,
                group: None,
                choices: None,
                clear_previous_actions: false,
            }
        }
    };

    let normalized_text = normalize_ai_notification_text(Some(&ai_reply.text), 3400);
    let text = normalized_text.as_deref().unwrap_or(UNAVAILABLE_REPLY);
    if needs_manual_controls(text) {
        if ai_reply.clear_previous_actions {
            assistant.borrow_mut().clear_proposals(user_id);
        }
        return send_manual_controls(&ctx, chat_id, user_id, text).await;
    }
    let reply_text = sanitize_for_telegram_html(text);

    let mut choices = ai_reply
        .choices
        .clone()
        .map(|offered| AssistantAddressChoices {
            prompt: sanitize_for_telegram_html(&offered.prompt),
            options: offered.options,
        });
    if choices.is_none()
        && ai_reply.address.is_none()
        && ai_reply.group.is_none()
        && !ai_reply.clear_previous_actions
    {
        if let Some(prev_choices) = offered_choices.filter(|list| !list.is_empty()) {
            choices = Some(AssistantAddressChoices {
                prompt: reply_text.clone(),
                options: prev_choices.to_vec(),
            });
        }
    }

    let delivered = deliver_assistant_reply(
        ctx,
        chat_id,
        user_id,
        &reply_text,
        &ai_reply,
        choices.as_ref(),
    )
    .await?;
    if delivered && ai_reply.address.is_none() && ai_reply.group.is_none() {
        if let Some(prompt) = super::selection::AddressPrompt::from_reply(text, choices.as_ref()) {
            let mut rt = assistant.borrow_mut();
            rt.prune_expired_proposals(chrono::Utc::now());
            rt.pending_detail.insert(user_id, prompt);
        }
    }

    Ok(true)
}

const CLARIFY_CHANGES: &str =
    "Уточніть дату й групу. Наприклад, «Що змінилося в графіку на завтра для групи 2.1?»";

fn change_filters(
    question: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(Option<chrono::NaiveDate>, Option<String>)> {
    use dtek_ai::AssistantRequestedDay;
    use std::sync::LazyLock;
    // Consume a full calendar date before looking for group numbers such as 2.1.
    static DATE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(r"\b(?:\d{4}-\d{2}-\d{2}|\d{1,2}\.\d{1,2}\.\d{4})\b").ok()
    });
    static GROUP: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:gpv\s*)?[1-9]\d*\.[1-9]\d*\b").ok());
    // The journal has no city/address filter. Do not silently use a group with
    // the same number in a different region when a location is specified.
    static QUALIFIER: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"\b(?:у|в|для|по)\s+(\p{L}+)").ok());
    let dates = DATE.as_ref()?;
    if AssistantRequestedDay::is_comparison_or_period_request(question)
        || dates.find_iter(question).any(|m| {
            let format = if m.as_str().contains('-') {
                "%Y-%m-%d"
            } else {
                "%d.%m.%Y"
            };
            chrono::NaiveDate::parse_from_str(m.as_str(), format).is_err()
        })
    {
        return None;
    }
    let day = if AssistantRequestedDay::has_explicit_day(question) {
        Some(AssistantRequestedDay::resolve(question, None, now, false)?.date)
    } else {
        None
    };
    let lower = question.to_lowercase();
    let rest = dates.replace_all(&lower, " ");
    let groups = GROUP.as_ref()?;
    let mut found = groups.find_iter(&rest);
    let group = if let Some(m) = found.next() {
        // A short date without the year is not an unambiguous group.
        let before = &rest[..m.start()];
        if found.next().is_some() || before.split_whitespace().next_back() == Some("на") {
            return None;
        }
        Some(crate::parsing::try_normalize_manual_group_key(m.as_str())?)
    } else {
        None
    };
    let rest = groups.replace_all(&rest, "група");
    for qualifier in QUALIFIER.as_ref()?.captures_iter(&rest) {
        let word = qualifier.get(1)?.as_str();
        if ![
            "графі",
            "графи",
            "черг",
            "черз",
            "груп",
            "очеред",
            "відключ",
            "вимкнен",
            "отключ",
            "мене",
            "меня",
            "моє",
            "мої",
            "мое",
            "наш",
            "нас",
            "усіх",
            "всіх",
        ]
        .iter()
        .any(|prefix| word.starts_with(prefix))
        {
            return None;
        }
    }
    if rest.chars().any(|c| c.is_ascii_digit())
        || (group.is_none()
            && ["груп", "черг", "черз", "очеред"]
                .iter()
                .any(|s| rest.contains(s)))
        || [
            "вчора",
            "вчера",
            "понед",
            "вівтор",
            "середу",
            "четвер",
            "п’ятниц",
            "п'ятниц",
            "субот",
            "неділ",
            "вихідн",
            "місяц",
            "адресою",
            "адресу",
            "вул.",
            "вулиц",
        ]
        .iter()
        .any(|s| rest.contains(s))
    {
        return None;
    }
    Some((day, group))
}

// History timestamps are observation times. Only the labelled sections produced by
// build_change_history_summary_in_tz establish which day's schedule actually changed.
fn change_for_day(
    summary: &str,
    observed: chrono::NaiveDate,
    target: chrono::NaiveDate,
) -> Option<&str> {
    static LABEL: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(?:^|, )((?:на )?(?:сьогодні|завтра|післязавтра)|\d{2}\.\d{2}\.\d{4}): ",
        )
        .ok()
    });
    let summary = summary.split("; дод. інформація:").next()?;
    let (_, details) = summary.split_once("години відключень: ")?;
    let mut labels = LABEL.as_ref()?.captures_iter(details).peekable();
    while let Some(captures) = labels.next() {
        let date = match captures.get(1)?.as_str().to_lowercase().as_str() {
            "сьогодні" | "на сьогодні" => observed,
            "завтра" | "на завтра" => observed.succ_opt()?,
            "післязавтра" | "на післязавтра" => {
                observed.succ_opt()?.succ_opt()?
            }
            date => chrono::NaiveDate::parse_from_str(date, "%d.%m.%Y").ok()?,
        };
        if date == target {
            let start = captures.get(0)?.end();
            let end = labels
                .peek()
                .and_then(|c| c.get(0))
                .map_or(details.len(), |m| m.start());
            let detail = details[start..end].trim();
            return (!detail.is_empty()).then_some(detail);
        }
    }
    None
}

fn recent_changes(
    state: &BotPersistentState,
    user_id: i64,
    question: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let tz = dtek_core::time::KYIV_TZ;
    let today = now.with_timezone(&tz).date_naive();
    let Some((day, group)) = change_filters(question, now) else {
        return CLARIFY_CHANGES.into();
    };
    let mut scope = String::new();
    if let Some(day) = day {
        let _ = write!(scope, " на {}", day.format("%d.%m.%Y"));
    }
    if let Some(group) = &group {
        let _ = write!(scope, " · {}", build_manual_group_label(group));
    }
    let subscriptions = state
        .subscriptions
        .values()
        .filter(|sub| sub.owner_user_id == user_id)
        .filter(|sub| {
            group.as_ref().is_none_or(|key| {
                let current = sub
                    .manual_group_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or(sub.group_key.as_deref())
                    .or(sub.group_label.as_deref());
                !sub.is_all_groups_subscription
                    && !sub.line_selection_needs_confirmation
                    && current
                        .and_then(crate::parsing::try_normalize_manual_group_key)
                        .as_ref()
                        == Some(key)
            })
        })
        .collect::<Vec<_>>();
    if group.is_some() && subscriptions.len() > 1 {
        return format!(
            "Ця група є в кількох ваших графіках. Виберіть потрібний, щоб перевірити зміни{scope}."
        );
    }
    let mut changes = subscriptions
        .into_iter()
        .filter_map(|sub| {
            // A previous group's schedule cannot be attributed to the current one.
            let group_since = group.as_ref().and_then(|_| {
                sub.change_history
                    .iter()
                    .filter(|row| row.group_changed && row.timestamp_utc <= now)
                    .map(|row| row.timestamp_utc)
                    .max()
            });
            let (item, details) = sub
                .change_history
                .iter()
                .filter(|row| {
                    row.timestamp_utc <= now
                        && row.timestamp_utc.with_timezone(&tz).date_naive() == today
                        && group_since.is_none_or(|start| row.timestamp_utc >= start)
                        && (row.group_changed || row.schedule_changed)
                        && !row.summary.trim().is_empty()
                })
                .filter_map(|row| {
                    let details = match day {
                        Some(target) if row.schedule_changed => {
                            change_for_day(&row.summary, today, target)?
                        }
                        Some(_) => return None,
                        None => row.summary.trim(),
                    };
                    Some((row, details))
                })
                .max_by_key(|(row, _)| row.timestamp_utc)?;
            let label = if sub.address_label.trim().is_empty() {
                "Підписка"
            } else {
                sub.address_label.trim()
            };
            Some((
                item.timestamp_utc,
                format!(
                    "{} · {label}\n{details}",
                    item.timestamp_utc.with_timezone(&tz).format("%H:%M"),
                ),
            ))
        })
        .collect::<Vec<_>>();
    if changes.is_empty() {
        return format!("У журналі за сьогодні немає підтверджених змін графіка{scope}.");
    }
    changes.sort_unstable();
    changes.reverse();
    let mut text = format!(
        "Останні зміни графіка{scope}\nЖурнал за {}",
        today.format("%d.%m.%Y")
    );
    for (_, line) in changes {
        if text.encode_utf16().count() + line.encode_utf16().count() > 3500 {
            text.push_str("\nВмістилися лише окремі зміни. Перевірте графік потрібної адреси.");
            break;
        }
        text.push_str("\n\n");
        text.push_str(&line);
    }
    text
}

#[test]
fn history_response_is_scoped_to_owner_and_kyiv_date() {
    use dtek_core::models::{ChannelSubscriptionState, SubscriptionChangeHistoryItem};
    let mut state = BotPersistentState::default();
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-11T22:01:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    for (user_id, label, minutes) in [(11, "Потрібна", 0), (11, "Вчорашня", 3), (22, "Чужа", 0)]
    {
        let item = SubscriptionChangeHistoryItem {
            timestamp_utc: now - chrono::Duration::minutes(minutes),
            schedule_changed: true,
            summary: "Початок на 30 хв раніше".into(),
            ..Default::default()
        };
        state.subscriptions.insert(
            label.to_string(),
            ChannelSubscriptionState {
                owner_user_id: user_id,
                address_label: label.into(),
                change_history: vec![item],
                ..Default::default()
            },
        );
    }
    let answer = recent_changes(&state, 11, "Які зміни в графіку?", now);
    assert!(answer.contains("Потрібна") && answer.contains("Початок на 30 хв"));
    assert!(!answer.contains("Вчорашня") && !answer.contains("Чужа"));
    assert!(recent_changes(&state, 33, "Які зміни в графіку?", now)
        .contains("немає підтверджених змін"));
    assert!(assistant_intro(false, true).contains("Увімкнено запис"));
    assert!(!build_assistant_intro_text(false).contains(LOG_NOTICE));
}

#[test]
fn change_history_uses_target_day_and_group_before_selecting_the_latest_entry() {
    use dtek_core::models::{ChannelSubscriptionState, SubscriptionChangeHistoryItem};
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-11T22:05:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let mut state = BotPersistentState::default();
    for (owner, key, label) in [
        (11, "GPV2.1", "Потрібна"),
        (11, "GPV2.11", "Інша"),
        (22, "GPV2.1", "Чужа"),
    ] {
        let entry = |minutes, summary: &str| SubscriptionChangeHistoryItem {
            timestamp_utc: now - chrono::Duration::minutes(minutes),
            schedule_changed: true,
            summary: summary.to_string(),
            ..Default::default()
        };
        state.subscriptions.insert(label.to_string(), ChannelSubscriptionState {
            owner_user_id: owner,
            address_label: label.to_string(),
            manual_group_key: Some(key.to_string()),
            change_history: vec![
                entry(2, "Змінено: години відключень: На сьогодні: ранок, На завтра: 11:00 -> 12:00; дод. інформація: інше."),
                entry(1, "Змінено: години відключень: 12.12.2026: вечір."),
                entry(0, "Змінено: години відключень."),
            ],
            ..Default::default()
        });
    }
    let ask = |q| recent_changes(&state, 11, q, now);
    let question = "Що змінилось у графіку на завтра для групи 2.1?";
    assert!(AssistantReplyEvidence::is_changes_request(question));
    let answer = ask(question);
    assert_eq!(answer, ask("Що змінилося на завтра для групи 2.1?"));
    assert_eq!(
        answer,
        ask("Що змінилося у моєму графіку для групи № 2.1 на завтра?")
    );
    assert_eq!(answer, ask("Які зміни в графіку для 2.1 на завтра?"));
    assert!(
        answer.contains("13.12.2026")
            && answer.contains("Потрібна")
            && answer.contains("11:00 -> 12:00")
    );
    for excluded in ["Чужа", "Інша", "ранок", "вечір", "інше"] {
        assert!(!answer.contains(excluded), "{answer}");
    }
    assert_eq!(
        answer,
        ask("Що змінилось у графіку на 13.12.2026 для черги GPV2.1?")
    );
    assert!(ask("Що змінилось у графіку на сьогодні для групи 2.1?").contains("вечір"));
    for q in [
        "Що змінилось у графіку на сьогодні і завтра?",
        "Що змінилось у графіку груп 2.1 і 3.1?",
        "Що змінилось у графіку на 31.02.2026?",
        "Що змінилось у графіку вчора?",
        "Що змінилося для групи 2.1 у Києві?",
        "Які зміни у Дніпрі для групи 2.1?",
    ] {
        assert_eq!(ask(q), CLARIFY_CHANGES);
    }
    assert!(
        ask("Що змінилось у графіку на завтра для групи 4.1?").contains("немає підтверджених змін")
    );
    assert!(ask("Що змінилось у графіку на післязавтра для групи 2.1?")
        .contains("немає підтверджених змін"));
}

async fn send_manual_controls(
    ctx: &crate::assistant::AssistantContext<'_>,
    chat_id: i64,
    user_id: i64,
    message: &str,
) -> BotResult<bool> {
    let ports = ctx.ports;
    let config = ctx.config;
    let message = sanitize_for_telegram_html(message);
    let count = schedule_count(&ctx.state.borrow(), user_id);
    let mut rows = schedule_actions(count);
    rows.push(vec![InlineButton::callback(
        ASSISTANT_EXIT_BUTTON,
        "manage:menu:0",
    )]);
    let sent = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            &message,
            &rows,
            SendLane::Interactive,
        )
        .await?;
    let delivered = if !sent.success && sent.is_explicit_rejection {
        send_private_text_safe(ports, config, chat_id, &message)
            .await?
            .success
    } else {
        sent.success
    };
    ports.assistant.log_funnel_event(
        FunnelStage::ReplyDelivered,
        user_id,
        chat_id,
        &Uuid::new_v4().to_string(),
        Some("help"),
        None,
        delivered,
    );
    Ok(true)
}
