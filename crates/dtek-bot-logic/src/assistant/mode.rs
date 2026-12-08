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

use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressChoice, AssistantAddressChoices,
    AssistantAddressReply, BotPersistentState,
};

use crate::assistant::{
    help::try_handle_local_assistant_help, proposals::deliver_assistant_reply,
    send_private_text_safe, AssistantRuntime,
};
use crate::error::BotResult;
use crate::outage_text::build_manual_group_label;
use crate::parsing::{
    extract_assistant_question_scope, sanitize_for_telegram_html, ASSISTANT_EXIT_BUTTON,
    ASSISTANT_NEW_CHAT_BUTTON, MAIN_MENU_ASSISTANT_BUTTON,
};
use crate::ports::{AssistantQueryRequest, BotPorts, BotRuntimeConfig, SendLane, TelegramPort};
use crate::state::BotRuntimeState;

/// Telegram typing action refresh interval matching `AssistantTypingIndicator.cs:19`.
pub const ASSISTANT_TYPING_INTERVAL: Duration = Duration::from_secs(4);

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
                    if let Err(err) = telegram.send_chat_action(&bot_token, chat_id, "typing").await {
                        debug!(chat_id, error = %err, "Assistant typing action unavailable");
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
        return Some(
            "GPT-помічник зараз недоступний. Відкрийте «Адреси» у головному меню або зверніться до адміністратора.",
        );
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
    let mut lines = vec![
        "GPT-помічник. Просто напишіть своє питання у цьому чаті.",
        "",
        "Приклади:",
        "• Харківське шосе 61а — покажи графік.",
        "• Група 2.1 у Києві — покажи графік на завтра.",
        "• Коли найближче відключення за моїми адресами?",
        "• Порівняй мої графіки на сьогодні й завтра.",
        "• Що змінилось у графіку моєї адреси?",
        "• Що зробити, якщо група визначилась неправильно?",
        "Можна відповідати коротко й ставити уточнення: «а завтра?», «так», «друга адреса».",
        "«Новий діалог» — очистити розмову. «Головне меню» — завершити розмову з помічником.",
    ];
    if is_admin {
        lines.push(
            "Адміністратору також доступні загальна статистика, діагностика й читання бази. Наприклад: «Який стан сервісу?».",
        );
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

/// Sends the native assistant reply keyboard (`🆕 Новий діалог`, `🏠 Головне меню`).
pub(crate) async fn send_assistant_keyboard(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<bool> {
    let buttons = vec![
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
    if let Some(issue) = resolve_assistant_availability_issue(&config.bot) {
        return Ok(AssistantControlOutcome::ReturnToMainMenu {
            notice: Some(issue.to_string()),
        });
    }

    let intro = build_assistant_intro_text(config.is_admin(user_id));
    if !send_assistant_keyboard(ports, config, chat_id, &intro).await? {
        return Ok(AssistantControlOutcome::Handled);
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

    Ok(AssistantControlOutcome::Handled)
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
        let _ = send_assistant_keyboard(
            ports,
            config,
            chat_id,
            "Діалог очищено. Напишіть нове питання звичайним повідомленням.",
        )
        .await?;
    } else {
        let _ = send_private_text_safe(
            ports,
            config,
            chat_id,
            "Діалог очищено. Напишіть нове питання або натисніть «GPT-помічник».",
        )
        .await?;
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
    let _ = send_assistant_keyboard(
        ports,
        config,
        chat_id,
        "Діалог очищено. Напишіть нове питання звичайним повідомленням.",
    )
    .await?;
    Ok(AssistantControlOutcome::Handled)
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
        let intro = build_assistant_intro_text(is_admin);
        let _ = send_private_text_safe(ports, config, chat_id, &intro).await?;
        return Ok(true);
    }

    if chosen_address.is_none()
        && offered_choices.is_none()
        && !include_all_users_context
        && try_handle_local_assistant_help(
            state, assistant, ports, config, chat_id, user_id, &question,
        )
        .await?
    {
        return Ok(true);
    }

    if let Some(issue) = resolve_assistant_availability_issue(&config.bot) {
        if is_implicit_request {
            return Ok(false);
        }
        let _ = send_private_text_safe(ports, config, chat_id, issue).await?;
        return Ok(true);
    }

    let subscriptions_summary = {
        let st = state.borrow();
        let max_subs = config
            .bot
            .open_ai_assistant_context_max_subscriptions
            .max(1) as usize;
        build_user_subscriptions_summary(&st.persistent, user_id, max_subs)
    };

    let effective_question = if include_all_users_context {
        format!("Загальний огляд сервісу: {question}")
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
        Err(err) => {
            debug!(user_id, chat_id, error = %err, "Assistant ask_assistant failed");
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
    let reply_text = match normalized_text {
        Some(t) => sanitize_for_telegram_html(&t),
        None => "Зараз не вдалося отримати відповідь GPT. Спробуйте ще раз або натисніть «Головне меню», щоб відкрити свої адреси.".to_string(),
    };

    let mut choices = ai_reply
        .choices
        .clone()
        .map(|offered| AssistantAddressChoices {
            prompt: sanitize_for_telegram_html(&offered.prompt),
            options: offered.options,
        });
    if choices.is_none() && ai_reply.address.is_none() {
        if let Some(prev_choices) = offered_choices.filter(|list| !list.is_empty()) {
            choices = Some(AssistantAddressChoices {
                prompt: reply_text.clone(),
                options: prev_choices.to_vec(),
            });
        }
    }

    let _ = deliver_assistant_reply(
        ctx,
        chat_id,
        user_id,
        &reply_text,
        &ai_reply,
        choices.as_ref(),
    )
    .await?;

    Ok(true)
}
