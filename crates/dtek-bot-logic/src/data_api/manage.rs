//! Shared Data API address management UI and API/MQTT WebApp cabinet.
//!
//! Ported from `TelegramChannelOutageBotHostedService.DataApiManage.cs` and
//! `.DataApiManageLoading.cs` with `WidgetsBeta` removed completely (ADR-004).
//!
//! Main-loop safety contract:
//! - Handlers take `&Rc<RefCell<BotRuntimeState>>` and NEVER hold `Ref` or `RefMut` across `.await`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use url::Url;

use dtek_core::models::{
    ChannelSubscriptionState, DtekDataApiSubscription, DtekDataApiSubscriptionUpdate,
    DtekDataApiUser, SetupSessionState, SetupStep, TelegramApiResult,
};
use dtek_core::regions::source_id_for_region;

use crate::data_api::adapter::read_setup_address_lines;
use crate::data_api::routing::{data_api_enabled, DataApiRoutingState};
use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::{data_api_settlement, sha256_lower};
use crate::fsm::helpers::find_owned_subscription_by_selector;
use crate::fsm::manage::saved_address_reuse_callback;
use crate::labels::{
    button_text_length, clean_button_text, fit_address_button_label, fit_button_label,
    fit_chat_button_label, BUTTON_LABEL_MAX_LENGTH,
};
use crate::outage_text::try_extract_group_number;
use crate::parsing::{
    build_manage_target_payload, sanitize_for_telegram_html, try_parse_manage_callback_data,
    MAIN_MENU_SAVED_BUTTON, MAIN_MENU_SCHEDULES_BUTTON, MAIN_MENU_SCHEDULE_BUTTON,
};
use crate::ports::{
    BotPorts, BotRuntimeConfig, DataApiPort, InlineButton, SendLane, SendTextRequest,
};
use crate::state::BotRuntimeState;

/// Number of shared addresses or linked chat rows shown per page (`DataApiManage.cs:14`).
pub const SHARED_MANAGE_PAGE_SIZE: usize = 6;
/// Pagination button label for previous chats (`DataApiManage.cs:16`).
pub const SHARED_PREVIOUS_CHATS_LABEL: &str = "⬅️ Попередні чати";
/// Pagination button label for next chats (`DataApiManage.cs:17`).
pub const SHARED_NEXT_CHATS_LABEL: &str = "Наступні чати ➡️";
/// Notice displayed when switching to local `/channels` publication view (`DataApiManage.cs:364`).
pub const LOCAL_PUBLICATION_NOTICE: &str = "Пауза підключення діє лише в обраному чаті.";

const PUBLICATION_HINT_MAX_LENGTH: usize = 12;
const SETTLEMENT_TYPE_PREFIXES: &[&str] = &["м. ", "с. ", "смт. ", "смт ", "с-ще ", "сел. "];

/// Short-lived confirmation token for destructive/global shared-address actions (`pause`, `delete`).
#[derive(Clone, PartialEq, Eq)]
pub struct SharedAddressConfirmation {
    pub token: String,
    pub subscription_id: i64,
    pub list_page: i32,
    pub binding_page: i32,
    pub action: String,
    pub scope_hash: String,
    pub expires_at_utc: DateTime<Utc>,
}

impl fmt::Debug for SharedAddressConfirmation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedAddressConfirmation")
            .field("token", &"[REDACTED]")
            .field("subscription_id", &self.subscription_id)
            .field("list_page", &self.list_page)
            .field("binding_page", &self.binding_page)
            .field("action", &self.action)
            .field("scope_hash", &self.scope_hash)
            .field("expires_at_utc", &self.expires_at_utc)
            .finish()
    }
}

/// Main-loop transient UI state for shared-address confirmations and rate-limit cooldowns.
#[derive(Default)]
pub struct SharedManageUiState {
    pub confirmations: HashMap<i64, SharedAddressConfirmation>,
    pub retry_after: HashMap<i64, (String, DateTime<Utc>)>,
    pub user_revisions: HashMap<i64, u64>,
}

impl fmt::Debug for SharedManageUiState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedManageUiState")
            .field("confirmations_count", &self.confirmations.len())
            .field("retry_after_count", &self.retry_after.len())
            .field("user_revisions", &self.user_revisions)
            .finish()
    }
}

/// Parameters for [`render_shared_addresses_list`].
#[derive(Debug, Clone)]
pub struct SharedListRequest<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub requested_page: i32,
    pub edit_message_id: Option<i32>,
    pub notice: Option<&'a str>,
    pub now_utc: DateTime<Utc>,
}

/// Parameters for [`render_shared_address_card`].
#[derive(Debug, Clone)]
pub struct SharedCardRequest<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub list_page: i32,
    pub binding_page: i32,
    pub edit_message_id: Option<i32>,
    pub notice: Option<&'a str>,
}

/// Incoming callback context passed to [`handle_shared_callback`].
#[derive(Debug, Clone)]
pub struct SharedCallbackInput<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub message_id: i32,
    pub callback_id: &'a str,
    pub data: Option<&'a str>,
    pub now_utc: DateTime<Utc>,
}

/// Parameters for issuing a shared-address confirmation token.
#[derive(Clone)]
pub struct IssueConfirmationRequest<'a> {
    pub user_id: i64,
    pub subscription_id: i64,
    pub list_page: i32,
    pub binding_page: i32,
    pub action: &'a str,
    pub bot_token: &'a str,
    pub connection_key: &'a str,
    pub now_utc: DateTime<Utc>,
}

impl fmt::Debug for IssueConfirmationRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssueConfirmationRequest")
            .field("user_id", &self.user_id)
            .field("subscription_id", &self.subscription_id)
            .field("list_page", &self.list_page)
            .field("binding_page", &self.binding_page)
            .field("action", &self.action)
            .field("bot_token", &"[REDACTED]")
            .field("connection_key", &"[REDACTED]")
            .field("now_utc", &self.now_utc)
            .finish()
    }
}

fn confirmation_scope_hash(bot_token: &str, connection_key: &str) -> String {
    let payload = format!("{bot_token}\0{connection_key}");
    sha256_lower(payload.as_bytes())
}

impl SharedManageUiState {
    /// Issues a fresh 10-minute confirmation token for `user_id` (`DataApiManage.cs:23-33`).
    pub fn issue_confirmation(
        &mut self,
        req: &IssueConfirmationRequest<'_>,
    ) -> SharedAddressConfirmation {
        self.confirmations
            .retain(|_, c| c.expires_at_utc > req.now_utc);
        let mut bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut bytes);
        let confirmation = SharedAddressConfirmation {
            token: hex::encode_upper(bytes),
            subscription_id: req.subscription_id,
            list_page: req.list_page,
            binding_page: req.binding_page,
            action: req.action.to_string(),
            scope_hash: confirmation_scope_hash(req.bot_token, req.connection_key),
            expires_at_utc: req.now_utc + Duration::minutes(10),
        };
        self.confirmations.insert(req.user_id, confirmation.clone());
        confirmation
    }

    /// Revokes a confirmation token if it still matches the currently stored entry.
    pub fn revoke_confirmation(&mut self, user_id: i64, token: &str) {
        if self
            .confirmations
            .get(&user_id)
            .is_some_and(|c| c.token == token)
        {
            self.confirmations.remove(&user_id);
        }
    }

    /// Validates and consumes a confirmation token for `(user_id, action, token)`.
    pub fn take_valid_confirmation(
        &mut self,
        user_id: i64,
        action: &str,
        token: &str,
        bot_token: &str,
        connection_key: &str,
        now_utc: DateTime<Utc>,
    ) -> Option<SharedAddressConfirmation> {
        let expected_scope = confirmation_scope_hash(bot_token, connection_key);
        let valid = self.confirmations.get(&user_id).is_some_and(|c| {
            c.token == token
                && format!("{}_ok", c.action) == action
                && c.scope_hash == expected_scope
                && c.expires_at_utc > now_utc
        });
        if valid {
            self.confirmations.remove(&user_id)
        } else {
            None
        }
    }

    /// Increments the local UI revision for `user_id` so stale reads are invalidated.
    pub fn bump_user_revision(&mut self, user_id: i64) -> u64 {
        let entry = self.user_revisions.entry(user_id).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }
}

/// High-level dispatch result returned by [`handle_shared_callback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedCallbackOutcome {
    /// Callback was not a `shared:*` (or legacy-mode `manage:list`) action.
    NotHandled,
    /// Callback was handled completely by `data_api::manage`.
    Handled,
    /// User chose to switch to local `/channels` publication view.
    SwitchToLocalChannels {
        page: i32,
        edit_message_id: Option<i32>,
        notice: String,
    },
    /// User started binding a shared address (`shared:bind:...`) and a `SetupSessionState`
    /// has been saved into `BotRuntimeState::persistent.setup_sessions`.
    BindSessionStarted {
        subscription_id: i64,
        needs_line_choice: bool,
        retire_message_ids: Vec<i32>,
    },
}

/// Resolves the Telegram WebApp URL for the API & MQTT personal cabinet (`DataApiManage.cs:310-321`).
#[must_use]
pub fn resolve_api_cabinet_web_app_url(config: &BotRuntimeConfig) -> String {
    let raw = config.data_api.base_url.trim();
    if raw.is_empty() {
        return "https://power-api.example.invalid/telegram".to_string();
    }
    match Url::parse(raw) {
        Ok(uri)
            if matches!(uri.scheme(), "https" | "http")
                && uri.host_str().is_some()
                && uri.username().is_empty()
                && uri.password().is_none()
                && uri.query().is_none()
                && uri.fragment().is_none() =>
        {
            format!("{}/telegram", raw.trim_end_matches('/'))
        }
        _ => "https://power-api.example.invalid/telegram".to_string(),
    }
}

/// Handles `/api`, `/cabinet`, and `/mqtt` commands: displays canonical Data API account status,
/// address quota usage (when Data API is enabled and reachable), and the Telegram WebApp cabinet link
/// (`DataApiManage.cs:323-362`).
pub async fn send_api_cabinet(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
) -> BotResult<bool> {
    // Read routing state inside a short scope and drop Ref before any .await!
    let api_enabled = {
        let runtime = state.borrow();
        let routing = DataApiRoutingState::from_runtime(&runtime, config);
        data_api_enabled(config, &routing)
    };

    let cabinet_url = resolve_api_cabinet_web_app_url(config);
    let mut text = String::from(
        "🔑 Особистий кабінет API та MQTT\n\n\
         У веб-кабінеті ваші адреси з Telegram доступні автоматично (без логіна та пароля):\n\
         • Особистий токен API — для отримання стану та графіків ваших адрес через HTTP API;\n\
         • Доступ до MQTT — миттєві оновлення стану без опитування (для Home Assistant, Node-RED та розумного дому);\n\
         • Керування збереженими адресами та їхніми назвами.\n\n",
    );

    if api_enabled && user_id > 0 {
        if let Some(api) = &ports.data_api {
            if let Ok(user) = api.get_user(user_id).await {
                let status_line = if !user.enabled {
                    "Стан облікового запису: ⛔ вимкнено адміністратором."
                } else if user.telegram_blocked_at.is_some() {
                    "Стан облікового запису: ⚠️ бот позначений як заблокований."
                } else {
                    "Стан облікового запису: ✅ активний."
                };
                text.push_str(status_line);
                text.push('\n');
                text.push_str(&format!(
                    "Використано адрес: {}/{}.\n\n",
                    user.address_count, user.address_limit
                ));
            }
        }
    }

    text.push_str("Натисніть кнопку нижче, щоб відкрити кабінет у Telegram:");

    let mut footer_row = Vec::new();
    if api_enabled {
        footer_row.push(InlineButton::callback(
            MAIN_MENU_SAVED_BUTTON,
            "shared:list:0",
        ));
    }
    footer_row.push(InlineButton::callback("🏠 Головне меню", "manage:menu:0"));

    let rows = vec![
        vec![InlineButton::web_app(
            "🔑 Відкрити кабінет (API та MQTT)",
            cabinet_url,
        )],
        footer_row,
    ];

    send_or_edit_inline_keyboard(ports, config, chat_id, None, &text, &rows).await
}

/// Fetches the user's canonical shared address list from Data API and sends/edits the
/// inline keyboard list view (`DataApiManage.cs:51-61`, `DataApiManageLoading.cs:41-195`).
pub async fn render_shared_addresses_list(
    state: &Rc<RefCell<BotRuntimeState>>,
    ui_state: &Rc<RefCell<SharedManageUiState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    req: &SharedListRequest<'_>,
) -> BotResult<bool> {
    let SharedListRequest {
        chat_id,
        user_id,
        requested_page,
        edit_message_id,
        notice,
        now_utc,
    } = *req;
    if chat_id != user_id || user_id <= 0 {
        return Ok(false);
    }

    let api_enabled = {
        let mut runtime = state.borrow_mut();
        runtime.data_api_legacy_manage_users.remove(&user_id);
        let routing = DataApiRoutingState::from_runtime(&runtime, config);
        data_api_enabled(config, &routing)
    };
    if !api_enabled {
        return Ok(false);
    }

    let Some(api) = &ports.data_api else {
        return Ok(false);
    };

    let page = requested_page.max(0);
    let schedules_label = if state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .filter(|sub| sub.owner_user_id == user_id)
        .take(2)
        .count()
        == 1
    {
        MAIN_MENU_SCHEDULE_BUTTON
    } else {
        MAIN_MENU_SCHEDULES_BUTTON
    };
    let connection_payload = format!(
        "{}\n{}",
        config.data_api.base_url, config.data_api.service_token
    );
    let connection_scope = sha256_lower(connection_payload.as_bytes());

    let is_rate_limited = {
        let ui = ui_state.borrow();
        ui.retry_after
            .get(&user_id)
            .is_some_and(|(key, until)| key == &connection_scope && *until > now_utc)
    };
    if is_rate_limited {
        let loading_text = "⏳ Забагато запитів. Зачекайте трохи й натисніть «Оновити».";
        let footer = shared_manage_footer(page, schedules_label);
        return send_or_edit_inline_keyboard(
            ports,
            config,
            chat_id,
            edit_message_id,
            loading_text,
            &footer,
        )
        .await;
    }

    match load_all_user_subscriptions(api.as_ref(), user_id).await {
        Ok((user, addresses)) => {
            let (text, buttons) =
                shared_list_view(&user, &addresses, page, notice, schedules_label);
            send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &text, &buttons)
                .await
        }
        Err(BotLogicError::Cancelled) => Err(BotLogicError::Cancelled),
        Err(err) => {
            if let BotLogicError::DataApi {
                status_code: Some(429),
                retry_after_secs,
                ..
            } = &err
            {
                let delay_secs = retry_after_secs.unwrap_or(5).max(1);
                let mut ui = ui_state.borrow_mut();
                ui.retry_after.retain(|_, (_, until)| *until > now_utc);
                ui.retry_after.insert(
                    user_id,
                    (
                        connection_scope,
                        now_utc + Duration::seconds(i64::try_from(delay_secs).unwrap_or(30)),
                    ),
                );
            }
            let text = if is_retryable_manage_list_error(&err) {
                "⏳ Список адрес тимчасово недоступний. Спробуйте «Оновити» трохи пізніше."
            } else {
                manage_list_failure_text(&err)
            };
            let footer = shared_manage_footer(page, schedules_label);
            send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, text, &footer)
                .await
        }
    }
}

/// Renders the shared address detail card showing linked local Telegram chats/channels and
/// address-wide controls (`DataApiManage.cs:263-279`).
pub async fn render_shared_address_card(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    row: &DtekDataApiSubscription,
    req: &SharedCardRequest<'_>,
) -> BotResult<bool> {
    let SharedCardRequest {
        chat_id,
        user_id,
        list_page,
        binding_page,
        edit_message_id,
        notice,
    } = *req;
    if user_id <= 0 || chat_id != user_id {
        return Ok(false);
    }
    let publications = {
        let runtime = state.borrow();
        let routing = DataApiRoutingState::from_runtime(&runtime, config);
        let mut pubs: Vec<ChannelSubscriptionState> = runtime
            .persistent
            .subscriptions
            .values()
            .filter(|local| is_mapped_shared_publication(&routing, local, user_id, row))
            .cloned()
            .collect();
        pubs.sort_by(|a, b| {
            a.channel_chat_id
                .cmp(&b.channel_chat_id)
                .then_with(|| a.message_thread_id.cmp(&b.message_thread_id))
        });
        pubs
    };

    let (text, buttons) =
        build_shared_manage_card_view(row, &publications, list_page, binding_page, notice);
    send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &text, &buttons).await
}

// Address reuse edits one publication, unlike a plain shared:bind which adds a chat.
// Validate the exact owner, selector and settings revision before listing any addresses.
fn reuse_target(
    state: &BotRuntimeState,
    owner: i64,
    action: &str,
    payload: &str,
) -> Option<(ChannelSubscriptionState, i32, Option<i64>, i32)> {
    let parts: Vec<_> = payload.split('|').collect();
    let (selector, page, address, offset) = match (action, parts.as_slice()) {
        ("rl", [sel, page, _]) => (sel, page, None, 0),
        ("rl", [sel, page, _, offset]) => (sel, page, None, offset.parse::<i32>().ok()?),
        ("rs", [sel, address, page, _]) => (sel, page, Some(address.parse::<i64>().ok()?), 0),
        _ => return None,
    };
    let page = page.parse::<i32>().ok()?;
    if page < 0 || offset < 0 || address.is_some_and(|id| id <= 0) {
        return None;
    }
    let local = find_owned_subscription_by_selector(state, owner, selector)?;
    let mut expected = saved_address_reuse_callback(&local, address, page);
    if offset > 0 {
        expected.push_str(&format!("|{offset}"));
    }
    (expected == format!("shared:{action}:{payload}")).then_some((local, page, address, offset))
}

pub(crate) async fn show_reusable_addresses(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    local: &ChannelSubscriptionState,
    return_page: i32,
    offset: i32,
    message_id: Option<i32>,
) -> BotResult<()> {
    let Some(api) = ports.data_api.as_ref() else {
        return Ok(());
    };
    let owner = local.owner_user_id;
    let mut buttons = Vec::new();
    let mut text =
        "Оберіть збережену адресу для цього чату.\nПеред зміною перевірте групу.".to_string();
    let size = SHARED_MANAGE_PAGE_SIZE as i32;
    let list = saved_address_reuse_callback(local, None, return_page);
    match api.get_subscriptions(owner, offset, size).await {
        Ok(page) if page.user.enabled => {
            for row in &page.subscriptions {
                let data = saved_address_reuse_callback(local, Some(row.id), return_page);
                if row.id <= 0 || data.len() > 64 {
                    continue;
                }
                let icon = if row.enabled { "📍" } else { "⏸" };
                let address = fit_address_button_label(
                    Some(&row.settlement),
                    Some(&row.street),
                    Some(&row.building),
                    BUTTON_LABEL_MAX_LENGTH,
                );
                buttons.push(vec![InlineButton::callback(
                    format!("{icon} {address}"),
                    data,
                )]);
            }
            if buttons.is_empty() {
                text = "На цій сторінці немає доступних адрес.".into();
            }
            let mut nav = Vec::new();
            if offset > 0 {
                let prev = (offset - size).max(0);
                let data = if prev == 0 {
                    list.clone()
                } else {
                    format!("{list}|{prev}")
                };
                nav.push(InlineButton::callback("⬅️ Попередні", data));
            }
            if let Some(next) = page.next_offset.filter(|&n| n > offset) {
                nav.push(InlineButton::callback("Наступні ➡️", format!("{list}|{next}")));
            }
            if !nav.is_empty() {
                buttons.push(nav);
            }
        }
        Ok(_) => text = "Обліковий запис вимкнено. Адресу не змінено.".into(),
        Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
        Err(_) => {
            text = "Не вдалося завантажити адреси. Спробуйте ще раз.".into();
            buttons.push(vec![InlineButton::callback("🔄 Повторити", list)]);
        }
    }
    let back = build_manage_target_payload(&local.subscription_id, return_page);
    buttons.push(vec![InlineButton::callback(
        "⬅️ До налаштувань",
        format!("manage:open:{back}"),
    )]);
    send_or_edit_inline_keyboard(ports, config, owner, message_id, &text, &buttons).await?;
    Ok(())
}

/// Handles `shared:*` inline button callbacks (list, refresh, open, pause/resume + confirmation,
/// delete confirm/execute, bind chat/channel, switch to local `/channels` view) and legacy-mode
/// `manage:list` return buttons (`DataApiManage.cs:63-261`).
pub async fn handle_shared_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ui_state: &Rc<RefCell<SharedManageUiState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    input: &SharedCallbackInput<'_>,
) -> BotResult<SharedCallbackOutcome> {
    let SharedCallbackInput {
        chat_id,
        user_id,
        message_id,
        callback_id,
        data,
        now_utc,
    } = *input;
    let (api_enabled, is_legacy_manage_user) = {
        let runtime = state.borrow();
        let routing = DataApiRoutingState::from_runtime(&runtime, config);
        (
            data_api_enabled(config, &routing),
            runtime.data_api_legacy_manage_users.contains_key(&user_id),
        )
    };
    if !api_enabled {
        return Ok(SharedCallbackOutcome::NotHandled);
    }

    let raw = data.unwrap_or("").trim();
    let edit_message_id = (message_id > 0).then_some(message_id);

    if !raw.to_ascii_lowercase().starts_with("shared:") {
        if is_legacy_manage_user {
            if let Some((action, payload)) = try_parse_manage_callback_data(Some(raw)) {
                if action == "list" {
                    let _ = ports
                        .telegram
                        .answer_callback_query(&config.bot.bot_token, callback_id, None)
                        .await;
                    if chat_id != user_id || user_id <= 0 {
                        return Ok(SharedCallbackOutcome::Handled);
                    }
                    let legacy_page = payload.parse::<i32>().unwrap_or(0).max(0);
                    return Ok(SharedCallbackOutcome::SwitchToLocalChannels {
                        page: legacy_page,
                        edit_message_id,
                        notice: LOCAL_PUBLICATION_NOTICE.to_string(),
                    });
                }
            }
        }
        return Ok(SharedCallbackOutcome::NotHandled);
    }

    if chat_id != user_id || user_id <= 0 {
        let _ = ports
            .telegram
            .answer_callback_query(
                &config.bot.bot_token,
                callback_id,
                Some("Керуйте адресами у власному приватному чаті з ботом."),
            )
            .await;
        return Ok(SharedCallbackOutcome::Handled);
    }

    let _ = ports
        .telegram
        .answer_callback_query(&config.bot.bot_token, callback_id, None)
        .await;

    let mut parts = raw.splitn(3, ':');
    let _prefix = parts.next();
    let Some(action_raw) = parts.next() else {
        return Ok(SharedCallbackOutcome::Handled);
    };
    let Some(payload) = parts.next() else {
        return Ok(SharedCallbackOutcome::Handled);
    };
    let action = action_raw.to_ascii_lowercase();
    let confirmed_action = matches!(action.as_str(), "pause_ok" | "resume_ok" | "delete_ok");

    if action != "noop" && !confirmed_action {
        ui_state.borrow_mut().confirmations.remove(&user_id);
    }

    match action.as_str() {
        "noop" => return Ok(SharedCallbackOutcome::Handled),
        "list" | "refresh" => {
            let page = payload.parse::<i32>().unwrap_or(0).max(0);
            let _ = render_shared_addresses_list(
                state,
                ui_state,
                ports,
                config,
                &SharedListRequest {
                    chat_id,
                    user_id,
                    requested_page: page,
                    edit_message_id,
                    notice: None,
                    now_utc,
                },
            )
            .await?;
            return Ok(SharedCallbackOutcome::Handled);
        }
        "legacy" => {
            {
                let mut runtime = state.borrow_mut();
                runtime.data_api_legacy_manage_users.insert(user_id, true);
            }
            let page = payload.parse::<i32>().unwrap_or(0).max(0);
            return Ok(SharedCallbackOutcome::SwitchToLocalChannels {
                page,
                edit_message_id,
                notice: LOCAL_PUBLICATION_NOTICE.to_string(),
            });
        }
        _ => {}
    }

    let connection_key = format!(
        "{}\n{}",
        config.data_api.base_url, config.data_api.service_token
    );

    let mut editing = None;
    let (subscription_id, list_page, binding_page) = if matches!(action.as_str(), "rl" | "rs") {
        let target = reuse_target(&state.borrow(), user_id, &action, payload);
        let Some((local, page, selected, offset)) = target else {
            send_or_edit_inline_keyboard(
                ports,
                config,
                user_id,
                edit_message_id,
                "Підключення змінилося. Відкрийте графік ще раз через /schedule.",
                &[vec![InlineButton::callback("📅 Мої графіки", "manage:schedules:0")]],
            )
            .await?;
            return Ok(SharedCallbackOutcome::Handled);
        };
        let Some(selected) = selected else {
            show_reusable_addresses(ports, config, &local, page, offset, edit_message_id).await?;
            return Ok(SharedCallbackOutcome::Handled);
        };
        editing = Some(local);
        (selected, page, 0)
    } else if confirmed_action {
        let maybe_conf = ui_state.borrow_mut().take_valid_confirmation(
            user_id,
            &action,
            payload,
            &config.bot.bot_token,
            &connection_key,
            now_utc,
        );
        let Some(conf) = maybe_conf else {
            let _ = ports
                .telegram
                .send_text(
                    &config.bot.bot_token,
                    SendTextRequest {
                        chat_id: chat_id.to_string(),
                        text: "Підтвердження застаріло. Відкрийте адресу та повторіть дію."
                            .to_string(),
                        lane: SendLane::Interactive,
                        ..SendTextRequest::default()
                    },
                )
                .await;
            return Ok(SharedCallbackOutcome::Handled);
        };
        (conf.subscription_id, conf.list_page, conf.binding_page)
    } else {
        let Some(parsed) = try_parse_shared_manage_target(payload) else {
            return Ok(SharedCallbackOutcome::Handled);
        };
        parsed
    };

    let Some(api) = &ports.data_api else {
        return Ok(SharedCallbackOutcome::Handled);
    };

    let mut row = match api.get_subscription(user_id, subscription_id).await {
        Ok(sub) => sub,
        Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
        Err(BotLogicError::DataApi {
            status_code: Some(404),
            ..
        }) => {
            invalidate_user_cache(state, ui_state, user_id);
            let _ = render_shared_addresses_list(
                state,
                ui_state,
                ports,
                config,
                &SharedListRequest {
                    chat_id,
                    user_id,
                    requested_page: list_page,
                    edit_message_id,
                    notice: Some("Адресу не знайдено у вашому списку. Можливо, її вже видалено."),
                    now_utc,
                },
            )
            .await?;
            return Ok(SharedCallbackOutcome::Handled);
        }
        Err(_) => {
            let _ = render_shared_addresses_list(
                state,
                ui_state,
                ports,
                config,
                &SharedListRequest {
                    chat_id,
                    user_id,
                    requested_page: list_page,
                    edit_message_id,
                    notice: Some(
                        "Не вдалося виконати дію. Перевірте стан адреси та повторіть пізніше.",
                    ),
                    now_utc,
                },
            )
            .await?;
            return Ok(SharedCallbackOutcome::Handled);
        }
    };

    match action.as_str() {
        "pause" if row.enabled => {
            let conf = ui_state
                .borrow_mut()
                .issue_confirmation(&IssueConfirmationRequest {
                    user_id,
                    subscription_id,
                    list_page,
                    binding_page,
                    action: "pause",
                    bot_token: &config.bot.bot_token,
                    connection_key: &connection_key,
                    now_utc,
                });
            let text = format!(
                "Призупинити адресу?\n\n{}\n\nНадсилання графіків за цією адресою призупиниться в усіх чатах.",
                sanitize_for_telegram_html(&shared_provider_address_text(&row))
            );
            let buttons = vec![
                vec![InlineButton::callback(
                    "⏸ Так, призупинити",
                    format!("shared:pause_ok:{}", conf.token),
                )],
                vec![InlineButton::callback(
                    "⬅️ Скасувати",
                    format!("shared:open:{subscription_id}|{list_page}|{binding_page}"),
                )],
            ];
            let delivered = send_or_edit_inline_keyboard(
                ports,
                config,
                chat_id,
                edit_message_id,
                &text,
                &buttons,
            )
            .await?;
            if !delivered {
                ui_state
                    .borrow_mut()
                    .revoke_confirmation(user_id, &conf.token);
            }
        }
        "pause" | "resume" | "pause_ok" | "resume_ok" => {
            let resume = matches!(action.as_str(), "resume" | "resume_ok");
            if row.enabled != resume {
                match api
                    .update_subscription(
                        user_id,
                        subscription_id,
                        &DtekDataApiSubscriptionUpdate {
                            label: None,
                            enabled: Some(resume),
                        },
                    )
                    .await
                {
                    Ok(updated) => row = updated,
                    Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                    Err(_) => {
                        let _ = render_shared_addresses_list(
                            state,
                            ui_state,
                            ports,
                            config,
                            &SharedListRequest {
                                chat_id,
                                user_id,
                                requested_page: list_page,
                                edit_message_id,
                                notice: Some("Не вдалося виконати дію. Перевірте стан адреси та повторіть пізніше."),
                                now_utc,
                            },
                        )
                        .await?;
                        return Ok(SharedCallbackOutcome::Handled);
                    }
                }
            }
            invalidate_user_cache(state, ui_state, user_id);
            // The card already states an address-wide pause.
            let notice = resume.then_some("Адресу увімкнено. Окремі паузи чатів збережено.");
            let _ = render_shared_address_card(
                state,
                ports,
                config,
                &row,
                &SharedCardRequest {
                    chat_id,
                    user_id,
                    list_page,
                    binding_page,
                    edit_message_id,
                    notice,
                },
            )
            .await?;
        }
        "delete" => {
            let address = shared_provider_address_text(&row);
            let label_line = if row.label.trim().is_empty() {
                String::new()
            } else {
                format!("Назва: {}\n", sanitize_for_telegram_html(&row.label))
            };
            let conf = ui_state
                .borrow_mut()
                .issue_confirmation(&IssueConfirmationRequest {
                    user_id,
                    subscription_id,
                    list_page,
                    binding_page,
                    action: "delete",
                    bot_token: &config.bot.bot_token,
                    connection_key: &connection_key,
                    now_utc,
                });
            let text = format!(
                "Видалити збережену адресу?\n\n{label_line}Адреса: {}\n\nНадсилання в усі чати припиниться. Надіслані повідомлення залишаться.",
                sanitize_for_telegram_html(&address)
            );
            let buttons = vec![
                vec![InlineButton::callback(
                    "🗑 Так, видалити",
                    format!("shared:delete_ok:{}", conf.token),
                )],
                vec![InlineButton::callback(
                    "⬅️ Скасувати",
                    format!("shared:open:{subscription_id}|{list_page}|{binding_page}"),
                )],
            ];
            let delivered = send_or_edit_inline_keyboard(
                ports,
                config,
                chat_id,
                edit_message_id,
                &text,
                &buttons,
            )
            .await?;
            if !delivered {
                ui_state
                    .borrow_mut()
                    .revoke_confirmation(user_id, &conf.token);
            }
        }
        "delete_ok" => {
            match api.delete_subscription(user_id, subscription_id).await {
                Ok(()) => {}
                Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                Err(_) => {
                    let _ = render_shared_addresses_list(
                        state,
                        ui_state,
                        ports,
                        config,
                        &SharedListRequest {
                            chat_id,
                            user_id,
                            requested_page: list_page,
                            edit_message_id,
                            notice: Some("Не вдалося виконати дію. Перевірте стан адреси та повторіть пізніше."),
                            now_utc,
                        },
                    )
                    .await?;
                    return Ok(SharedCallbackOutcome::Handled);
                }
            }
            invalidate_user_cache(state, ui_state, user_id);
            let state_snapshot = {
                let mut runtime = state.borrow_mut();
                let routing = DataApiRoutingState::from_runtime(&runtime, config);
                let mut changed = false;
                for local in runtime.persistent.subscriptions.values_mut() {
                    if is_mapped_shared_publication(&routing, local, user_id, &row) {
                        local.enabled = false;
                        local.updated_at_utc = now_utc;
                        changed = true;
                    }
                }
                if changed {
                    runtime.state_dirty = true;
                    runtime.publish_snapshot();
                    Some(runtime.persistent.clone())
                } else {
                    None
                }
            };
            if let Some(snapshot) = state_snapshot {
                ports
                    .state_store
                    .save_state(&config.state_db_path(), &snapshot)
                    .await?;
            }
            let _ = render_shared_addresses_list(
                state,
                ui_state,
                ports,
                config,
                &SharedListRequest {
                    chat_id,
                    user_id,
                    requested_page: list_page,
                    edit_message_id,
                    notice: Some("Адресу видалено. Надсилання в пов’язані чати припинено."),
                    now_utc,
                },
            )
            .await?;
        }
        "bind" | "rs" => {
            if let Some(local) = editing.as_ref() {
                let available = match api.get_user(user_id).await {
                    Ok(user) => user.enabled && row.id == subscription_id,
                    Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                    Err(_) => false,
                };
                if !available || !row.enabled {
                    let text = if !row.enabled {
                        "Адреса на паузі. Відновіть її у «Збережені адреси» або оберіть іншу."
                    } else {
                        "Не вдалося перевірити адресу. Підключення не змінено."
                    };
                    let back = saved_address_reuse_callback(local, None, list_page);
                    send_or_edit_inline_keyboard(
                        ports,
                        config,
                        user_id,
                        edit_message_id,
                        text,
                        &[
                            vec![InlineButton::callback("📋 Обрати іншу адресу", back)],
                            vec![InlineButton::callback(MAIN_MENU_SAVED_BUTTON, "shared:list:0")],
                        ],
                    )
                    .await?;
                    return Ok(SharedCallbackOutcome::Handled);
                }
            }
            let region_id = config
                .bot
                .region_sources
                .keys()
                .find(|key| source_id_for_region(key) == Some(row.source_id.as_str()))
                .cloned();
            let Some(region_id) = region_id else {
                let _ = render_shared_address_card(
                    state,
                    ports,
                    config,
                    &row,
                    &SharedCardRequest {
                        chat_id,
                        user_id,
                        list_page,
                        binding_page,
                        edit_message_id,
                        notice: Some("Це джерело не налаштовано для публікацій цього бота."),
                    },
                )
                .await?;
                return Ok(SharedCallbackOutcome::Handled);
            };

            let lines = read_setup_address_lines(Some(&row));
            // Reuse must pass through the owner's confirmation even for one line.
            let needs_line_choice = editing.is_some() || lines.len() > 1;
            let mut session = SetupSessionState {
                user_id,
                chat_id,
                region_id: Some(region_id),
                city: Some(row.settlement.clone()),
                street: Some(row.street.clone()),
                house: Some(row.building.clone()),
                step: if needs_line_choice {
                    SetupStep::AwaitAddressGroupConfirmation
                } else {
                    SetupStep::AwaitChannel
                },
                binding_shared_address_id: row.id,
                manage_return_list_page: list_page,
                setup_wizard_message_id: edit_message_id,
                house_keyboard_message_id: edit_message_id,
                updated_at_utc: now_utc,
                ..SetupSessionState::default()
            };
            if let Some(local) = editing {
                session.editing_subscription_id = local.subscription_id;
                session.editing_channel_chat_id = local.channel_chat_id;
            }
            if let [only_line] = lines.as_slice() {
                session.setup_line_id = only_line.id.clone();
                session.setup_line_label = only_line.label.clone();
                session.setup_suggested_group_key = only_line.group_key.clone();
            }

            let (retire_ids, snapshot) = {
                let mut runtime = state.borrow_mut();
                let session_key = user_id.to_string();
                let keep_id = session
                    .setup_wizard_message_id
                    .or(edit_message_id)
                    .unwrap_or(0);
                let mut retire = Vec::new();
                if let Some(prev) = runtime.persistent.setup_sessions.get(&session_key) {
                    if prev.chat_id == chat_id {
                        for maybe_id in [
                            prev.setup_wizard_message_id,
                            prev.house_keyboard_message_id,
                            prev.await_channel_message_id,
                            prev.setup_web_app_message_id,
                        ]
                        .into_iter()
                        .flatten()
                        {
                            if maybe_id > 0 && maybe_id != keep_id && !retire.contains(&maybe_id) {
                                retire.push(maybe_id);
                            }
                        }
                    }
                }
                runtime
                    .persistent
                    .setup_sessions
                    .insert(session_key, session);
                runtime.state_dirty = true;
                runtime.publish_snapshot();
                (retire, runtime.persistent.clone())
            };

            ports
                .state_store
                .save_state(&config.state_db_path(), &snapshot)
                .await?;
            for old_id in &retire_ids {
                let _ = ports
                    .telegram
                    .remove_inline_keyboard(
                        &config.bot.bot_token,
                        chat_id,
                        *old_id,
                        SendLane::Interactive,
                    )
                    .await;
            }

            return Ok(SharedCallbackOutcome::BindSessionStarted {
                subscription_id: row.id,
                needs_line_choice,
                retire_message_ids: retire_ids,
            });
        }
        "open" => {
            {
                let mut runtime = state.borrow_mut();
                runtime.data_api_legacy_manage_users.remove(&user_id);
            }
            let _ = render_shared_address_card(
                state,
                ports,
                config,
                &row,
                &SharedCardRequest {
                    chat_id,
                    user_id,
                    list_page,
                    binding_page,
                    edit_message_id,
                    notice: None,
                },
            )
            .await?;
        }
        _ => {}
    }

    Ok(SharedCallbackOutcome::Handled)
}

/// Parses `"<id>[|<list_page>[|<binding_page>]]"` (`DataApiManage.cs:377-385`).
#[must_use]
pub fn try_parse_shared_manage_target(payload: &str) -> Option<(i64, i32, i32)> {
    let pieces: Vec<&str> = payload.split('|').collect();
    if pieces.is_empty() || pieces.len() > 3 {
        return None;
    }
    let id = pieces.first()?.parse::<i64>().ok().filter(|&v| v > 0)?;
    let list_page = match pieces.get(1) {
        Some(p) => p.parse::<i32>().ok().filter(|&v| v >= 0)?,
        None => 0,
    };
    let binding_page = match pieces.get(2) {
        Some(p) => p.parse::<i32>().ok().filter(|&v| v >= 0)?,
        None => 0,
    };
    Some((id, list_page, binding_page))
}

/// Returns `true` when `local` belongs to `user_id` and matches `shared`'s exact address
/// (`DataApiManage.cs:371-375`).
#[must_use]
pub fn is_shared_address_publication(
    local: &ChannelSubscriptionState,
    user_id: i64,
    shared: &DtekDataApiSubscription,
) -> bool {
    local.owner_user_id == user_id
        && !local.is_all_groups_subscription
        && source_id_for_region(&local.region_id) == Some(shared.source_id.as_str())
        && data_api_settlement(&local.region_id, &local.city) == shared.settlement
        && local.street == shared.street
        && local.house == shared.building
}

/// Returns `true` when `local` has a saved Data API binding pointing to `shared` for `user_id`
/// (`DataApiManage.cs:366-369`).
#[must_use]
pub fn is_mapped_shared_publication(
    routing: &DataApiRoutingState,
    local: &ChannelSubscriptionState,
    user_id: i64,
    shared: &DtekDataApiSubscription,
) -> bool {
    let Some(saved) = routing.find_saved_binding(&local.subscription_id) else {
        return false;
    };
    saved.bot_id == routing.bot_id
        && saved.telegram_user_id == user_id
        && saved.user_subscription_id == shared.id
        && is_shared_address_publication(local, user_id, shared)
}

/// Builds the classic Telegram inline-keyboard shared addresses list view
/// (`DataApiManage.cs:387-424`, WidgetsBeta removed per ADR-004).
#[must_use]
pub fn build_shared_manage_list_view(
    user: &DtekDataApiUser,
    addresses: &[DtekDataApiSubscription],
    requested_page: i32,
    notice: Option<&str>,
) -> (String, Vec<Vec<InlineButton>>) {
    shared_list_view(
        user,
        addresses,
        requested_page,
        notice,
        MAIN_MENU_SCHEDULES_BUTTON,
    )
}

fn shared_list_view(
    user: &DtekDataApiUser,
    addresses: &[DtekDataApiSubscription],
    requested_page: i32,
    notice: Option<&str>,
    schedules_label: &str,
) -> (String, Vec<Vec<InlineButton>>) {
    let mut text = format!(
        "{MAIN_MENU_SAVED_BUTTON} · {} з {}\n",
        user.address_count, user.address_limit
    );
    if let Some(n) = notice.filter(|s| !s.trim().is_empty()) {
        text.push_str(&sanitize_for_telegram_html(n));
        text.push('\n');
    }
    if !user.enabled {
        text.push_str("\nОбліковий запис вимкнено адміністратором.\n");
    } else if addresses.is_empty() {
        text.push_str("\nТут ще немає адрес. Натисніть «Нова адреса», щоб додати першу.\n");
    } else {
        text.push_str(
            "\nВиберіть адресу, щоб додати чат чи канал або керувати всіма її графіками.\n",
        );
        if user.address_count > 0 && user.address_count >= user.address_limit {
            text.push_str("\nЛіміт адрес вичерпано. Адреси на паузі теж враховуються.\n");
        }
    }

    let pages = addresses.len().div_ceil(SHARED_MANAGE_PAGE_SIZE).max(1);
    let page = (requested_page.max(0) as usize).min(pages - 1);
    let start = page * SHARED_MANAGE_PAGE_SIZE;
    let end = (start + SHARED_MANAGE_PAGE_SIZE).min(addresses.len());

    let mut buttons: Vec<Vec<InlineButton>> = Vec::new();
    for row in addresses.iter().skip(start).take(end.saturating_sub(start)) {
        let icon = if !row.enabled {
            "⏸ "
        } else if !row.monitoring_active {
            "⚠️ "
        } else {
            "📍 "
        };
        // Two aliases such as "Дім" must not leave the user guessing which
        // address a button opens, even when the other address is on a later page.
        let title = shared_address_button_text(row);
        let ambiguous = addresses
            .iter()
            .any(|other| other.id != row.id && shared_address_button_text(other) == title);
        let title = if ambiguous {
            fit_button_label(
                Some(&shared_provider_address_text(row)),
                BUTTON_LABEL_MAX_LENGTH,
            )
        } else {
            title
        };
        let label = format!("{icon}{title}");
        buttons.push(vec![InlineButton::callback(
            label,
            format!("shared:open:{}|{page}", row.id),
        )]);
    }

    if pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(InlineButton::callback(
                "⬅️",
                format!("shared:list:{}", page - 1),
            ));
        }
        nav.push(InlineButton::callback(
            format!("{}/{pages}", page + 1),
            "shared:noop:0",
        ));
        if page + 1 < pages {
            nav.push(InlineButton::callback(
                "➡️",
                format!("shared:list:{}", page + 1),
            ));
        }
        buttons.push(nav);
    }

    buttons.extend(shared_manage_footer(page as i32, schedules_label));
    (text.trim().to_string(), buttons)
}

/// Builds the classic Telegram inline-keyboard shared address card view
/// (`DataApiManage.cs:493-567`, WidgetsBeta removed per ADR-004).
#[must_use]
pub fn build_shared_manage_card_view(
    row: &DtekDataApiSubscription,
    publications: &[ChannelSubscriptionState],
    list_page: i32,
    requested_binding_page: i32,
    notice: Option<&str>,
) -> (String, Vec<Vec<InlineButton>>) {
    let address_active = row.enabled && row.monitoring_active;
    let active_publications = if address_active {
        publications.iter().filter(|p| p.enabled).count()
    } else {
        0
    };
    let pages = publications.len().div_ceil(SHARED_MANAGE_PAGE_SIZE).max(1);
    let binding_page = (requested_binding_page.max(0) as usize).min(pages - 1);
    let start = binding_page * SHARED_MANAGE_PAGE_SIZE;
    let end = (start + SHARED_MANAGE_PAGE_SIZE).min(publications.len());

    let page_chats = &publications[start..end];
    let address = shared_provider_address_text(row);
    let mut text = String::new();
    if let Some(n) = notice.filter(|s| !s.trim().is_empty()) {
        text.push_str(&sanitize_for_telegram_html(n));
        text.push('\n');
    }

    if row.label.trim().is_empty() || is_shared_address_label_redundant(row) {
        text.push_str(&format!("📍 {}\n", sanitize_for_telegram_html(&address)));
    } else {
        text.push_str(&format!("📍 {}\n", sanitize_for_telegram_html(&row.label)));
        text.push_str(&sanitize_for_telegram_html(&address));
        text.push('\n');
    }

    if !row.enabled {
        text.push_str("⏸ Адреса на паузі в усіх чатах.\n");
    } else if !row.monitoring_active {
        text.push_str("⚠️ Збір даних призупинено. Зверніться до адміністратора.\n");
    }
    if row
        .catalog_presence
        .as_ref()
        .is_some_and(|p| p.status == "missing")
    {
        text.push_str("⚠️ Вулиці немає в довіднику оператора. Останні дані збережено.\n");
    }

    if publications.is_empty() {
        text.push_str(
            "\nЩоб отримувати графік у боті, групі чи каналі, натисніть «Додати чат або канал».\n",
        );
    } else {
        if address_active && active_publications == 0 {
            text.push_str("\nУсі чати на паузі. Виберіть чат, щоб відновити надсилання.\n");
        } else {
            text.push_str(&format!(
                "\nАктивні підключення — {active_publications} із {}.\n",
                publications.len()
            ));
        }
        if pages > 1 {
            text.push_str(&format!("Сторінка {} із {pages}.\n", binding_page + 1));
        }
        text.push_str("\n⚙️ Виберіть чат, щоб змінити лише його налаштування.\n");
        if row.enabled {
            text.push_str("Пауза й видалення адреси діють у всіх чатах.\n");
        } else {
            text.push_str("Відновлення адреси збереже паузи окремих чатів.\n");
        }
    }

    let safe_list_page = list_page.max(0);
    let address_target = if binding_page > 0 {
        format!("{}|{safe_list_page}|{binding_page}", row.id)
    } else {
        format!("{}|{safe_list_page}", row.id)
    };

    let mut buttons: Vec<Vec<InlineButton>> = Vec::new();
    if !row.enabled {
        buttons.push(vec![InlineButton::callback(
            "▶️ Відновити адресу",
            format!("shared:resume:{address_target}"),
        )]);
    }

    for publication in page_chats {
        let callback = format!(
            "manage:open:{}",
            build_manage_target_payload(&publication.subscription_id, safe_list_page)
        );
        if callback.len() > 64 {
            continue;
        }
        let (label, topic) = shared_publication_target(publication);
        let hint = publication_button_hint(publication, publications);
        let paused = if publication.enabled { "" } else { "⏸ " };
        let suffix = if hint.is_empty() {
            String::new()
        } else {
            format!(" · {hint}")
        };
        let budget = BUTTON_LABEL_MAX_LENGTH
            .saturating_sub(button_text_length(&suffix) + button_text_length(paused))
            .max(6);
        let chat = fit_chat_button_label(Some(&label), topic.as_deref(), budget);
        buttons.push(vec![InlineButton::callback(
            format!("⚙️ {paused}{chat}{suffix}"),
            callback,
        )]);
    }

    if pages > 1 {
        let mut nav = Vec::new();
        if binding_page > 0 {
            nav.push(InlineButton::callback(
                SHARED_PREVIOUS_CHATS_LABEL,
                format!(
                    "shared:open:{}|{safe_list_page}|{}",
                    row.id,
                    binding_page - 1
                ),
            ));
        }
        if binding_page + 1 < pages {
            nav.push(InlineButton::callback(
                SHARED_NEXT_CHATS_LABEL,
                format!(
                    "shared:open:{}|{safe_list_page}|{}",
                    row.id,
                    binding_page + 1
                ),
            ));
        }
        buttons.push(nav);
    }

    buttons.push(vec![InlineButton::callback(
        "➕ Додати чат або канал",
        format!("shared:bind:{}|{safe_list_page}", row.id),
    )]);
    if row.enabled {
        buttons.push(vec![InlineButton::callback(
            "⏸ Пауза для всіх чатів",
            format!("shared:pause:{address_target}"),
        )]);
    }
    buttons.push(vec![InlineButton::callback(
        "🗑 Видалити адресу",
        format!("shared:delete:{address_target}"),
    )]);
    buttons.push(vec![
        InlineButton::callback("⬅️ До адрес", format!("shared:list:{safe_list_page}")),
        InlineButton::callback("🏠 Головне меню", "manage:menu:0"),
    ]);

    (text.trim().to_string(), buttons)
}

/// Formats the canonical Ukrainian region + address display string (`DataApiManage.cs:599-607`).
#[must_use]
pub fn shared_provider_address_text(row: &DtekDataApiSubscription) -> String {
    let region_name = match row.source_id.as_str() {
        "dtek-kyiv" => "Київ",
        "dtek-kyiv-oblast" => "Київська область",
        "dtek-dnipro" => "Дніпропетровська область",
        "dtek-odesa" => "Одеська область",
        "dtek-donetsk" => "Донецька область",
        other => other,
    };
    [
        region_name,
        row.settlement.as_str(),
        row.street.as_str(),
        row.building.as_str(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(", ")
}

/// Computes a short disambiguating hint (`"гр. 3.2"` or `"лінія 2"`) when multiple power lines
/// of the same house publish into the same chat/topic (`PublicationFlow.cs:97-115`).
#[must_use]
pub fn publication_button_hint(
    publication: &ChannelSubscriptionState,
    publications: &[ChannelSubscriptionState],
) -> String {
    if publication.is_all_groups_subscription || publication.house.is_empty() {
        return String::new();
    }
    let siblings: Vec<&ChannelSubscriptionState> = publications
        .iter()
        .filter(|other| {
            !other.is_all_groups_subscription
                && !other
                    .subscription_id
                    .eq_ignore_ascii_case(&publication.subscription_id)
                && other.owner_user_id == publication.owner_user_id
                && other.channel_chat_id == publication.channel_chat_id
                && normalized_thread_id(other.message_thread_id)
                    == normalized_thread_id(publication.message_thread_id)
                && other.region_id.eq_ignore_ascii_case(&publication.region_id)
                && data_api_settlement(&other.region_id, &other.city)
                    == data_api_settlement(&publication.region_id, &publication.city)
                && other.street == publication.street
                && other.house == publication.house
        })
        .collect();
    if siblings.is_empty() {
        return String::new();
    }
    let group = publication_group_hint(publication);
    let line = publication_line_identity(&publication.selected_line_id);
    let hint = if !line.is_empty()
        && (group.is_empty()
            || siblings
                .iter()
                .any(|other| publication_group_hint(other) == group))
    {
        format!("лінія {line}")
    } else {
        group
    };
    fit_button_label(Some(&hint), PUBLICATION_HINT_MAX_LENGTH)
}

fn shared_manage_footer(page: i32, schedules_label: &str) -> Vec<Vec<InlineButton>> {
    let p = page.max(0);
    vec![
        vec![
            InlineButton::callback("➕ Нова адреса", "manage:add:0"),
            InlineButton::callback("🔄 Оновити", format!("shared:refresh:{p}")),
        ],
        vec![InlineButton::callback(
            schedules_label,
            "manage:schedules:0",
        )],
        vec![
            InlineButton::callback("⬅️ До додавання", "manage:new:0"),
            InlineButton::callback("🏠 Головне меню", "manage:menu:0"),
        ],
    ]
}

fn shared_address_button_text(row: &DtekDataApiSubscription) -> String {
    if row.label.trim().is_empty() {
        fit_address_button_label(
            Some(&row.settlement),
            Some(&row.street),
            Some(&row.building),
            BUTTON_LABEL_MAX_LENGTH,
        )
    } else {
        fit_button_label(Some(&row.label), BUTTON_LABEL_MAX_LENGTH)
    }
}

fn shared_publication_target(publication: &ChannelSubscriptionState) -> (String, Option<String>) {
    let is_private = publication
        .channel_chat_id
        .trim()
        .parse::<i64>()
        .ok()
        .is_some_and(|id| id > 0);
    let label = if is_private {
        "Особисто мені".to_string()
    } else if publication.channel_display_name.is_empty() {
        publication.channel_chat_id.clone()
    } else {
        publication.channel_display_name.clone()
    };
    let topic = publication
        .message_thread_id
        .filter(|&id| id > 0)
        .map(|id| {
            publication
                .message_thread_name
                .clone()
                .unwrap_or_else(|| id.to_string())
        });
    (label, topic)
}

fn is_shared_address_label_redundant(row: &DtekDataApiSubscription) -> bool {
    let key = |value: &str| -> String {
        value
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let label = clean_button_text(Some(&row.label));
    let label_keys = [key(&label), key(&strip_settlement_prefix(&label))];
    let local = [
        row.settlement.as_str(),
        row.street.as_str(),
        row.building.as_str(),
    ]
    .into_iter()
    .filter(|p| !p.is_empty())
    .collect::<Vec<_>>()
    .join(", ");
    let candidates = [
        shared_provider_address_text(row),
        local.clone(),
        strip_settlement_prefix(&local),
    ];
    candidates
        .iter()
        .map(|c| key(c))
        .any(|k| label_keys.contains(&k))
}

fn strip_settlement_prefix(value: &str) -> String {
    let lower = value.to_lowercase();
    for prefix in SETTLEMENT_TYPE_PREFIXES {
        let p_lower = prefix.to_lowercase();
        if lower.len() > p_lower.len() && lower.starts_with(&p_lower) {
            let chars = prefix.chars().count();
            return value
                .chars()
                .skip(chars)
                .collect::<String>()
                .trim_start()
                .to_string();
        }
    }
    value.to_string()
}

fn normalized_thread_id(thread_id: Option<i32>) -> Option<i32> {
    thread_id.filter(|&id| id > 0)
}

fn publication_line_identity(line_id: &str) -> &str {
    let trimmed = line_id.trim();
    if !trimmed.is_empty() && !trimmed.starts_with("reference-") {
        trimmed
    } else {
        ""
    }
}

fn publication_group_hint(publication: &ChannelSubscriptionState) -> String {
    let group = publication
        .manual_group_key
        .as_deref()
        .filter(|g| !g.trim().is_empty())
        .or(publication.group_key.as_deref())
        .unwrap_or("");
    if group.trim().is_empty() {
        return String::new();
    }
    match try_extract_group_number(Some(group)) {
        Some(num) => format!("гр. {num}"),
        None => clean_button_text(Some(group)),
    }
}

fn invalidate_user_cache(
    state: &Rc<RefCell<BotRuntimeState>>,
    ui_state: &Rc<RefCell<SharedManageUiState>>,
    user_id: i64,
) {
    ui_state.borrow_mut().bump_user_revision(user_id);
    let mut runtime = state.borrow_mut();
    runtime.bump_data_api_user_revision(user_id);
    runtime.data_api_live_subscriptions.clear();
}

async fn load_all_user_subscriptions(
    data_api: &dyn DataApiPort,
    user_id: i64,
) -> BotResult<(DtekDataApiUser, Vec<DtekDataApiSubscription>)> {
    const MAX_SUBSCRIPTION_PAGES: usize = 1_000;
    let mut rows = Vec::new();
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut offset = 0i32;
    let mut expected_total: Option<i32> = None;
    let mut pages_fetched = 0usize;

    let user = loop {
        pages_fetched += 1;
        if pages_fetched > MAX_SUBSCRIPTION_PAGES {
            return Err(BotLogicError::DataApi {
                classification: "invalid_response".to_string(),
                status_code: None,
                retry_after_secs: None,
                message: "Subscription pagination exceeded maximum page limit.".to_string(),
            });
        }
        let page = data_api.get_subscriptions(user_id, offset, 100).await?;
        let page_user = page.user;
        if !page_user.enabled {
            return Err(BotLogicError::DataApi {
                classification: "user_disabled".to_string(),
                status_code: Some(403),
                retry_after_secs: None,
                message: "User disabled.".to_string(),
            });
        }
        let total = *expected_total.get_or_insert(page.total);
        if total != page.total || page.subscriptions.iter().any(|r| !seen_ids.insert(r.id)) {
            return Err(BotLogicError::DataApi {
                classification: "invalid_response".to_string(),
                status_code: None,
                retry_after_secs: None,
                message: "Inconsistent subscription pagination response.".to_string(),
            });
        }
        rows.extend(page.subscriptions);
        let Some(next) = page.next_offset else {
            break page_user;
        };
        if next <= offset || next > 100_000 {
            return Err(BotLogicError::DataApi {
                classification: "invalid_response".to_string(),
                status_code: None,
                retry_after_secs: None,
                message: "Invalid subscription pagination offset.".to_string(),
            });
        }
        offset = next;
    };

    if expected_total.is_some_and(|t| rows.len() as i32 != t) {
        return Err(BotLogicError::DataApi {
            classification: "invalid_response".to_string(),
            status_code: None,
            retry_after_secs: None,
            message: "Subscription total mismatch.".to_string(),
        });
    }

    Ok((user, rows))
}

fn is_retryable_manage_list_error(err: &BotLogicError) -> bool {
    let BotLogicError::DataApi {
        classification,
        status_code,
        ..
    } = err
    else {
        return false;
    };
    if matches!(
        classification.as_str(),
        "configuration_changed"
            | "configuration_error"
            | "user_disabled"
            | "service_access_changed"
    ) {
        return false;
    }
    matches!(status_code, Some(408 | 429) | Some(500..=599))
        || matches!(
            classification.as_str(),
            "timeout" | "transport_error" | "invalid_response" | "response_too_large"
        )
}

fn manage_list_failure_text(err: &BotLogicError) -> &'static str {
    match err {
        BotLogicError::DataApi {
            status_code: Some(404),
            ..
        } => "📍 Збережені адреси\n\nНатисніть «Нова адреса», щоб додати першу.",
        BotLogicError::DataApi { classification, .. } if classification == "user_disabled" => {
            "Ваш обліковий запис вимкнено адміністратором."
        }
        _ => "📍 Збережені адреси\n\nНемає доступу до списку. Спробуйте ще раз або зверніться до адміністратора.",
    }
}

fn is_message_not_modified(result: &TelegramApiResult) -> bool {
    !result.success
        && result
            .response_body
            .as_deref()
            .or(result.error_text.as_deref())
            .is_some_and(|body| {
                body.to_ascii_lowercase()
                    .contains("message is not modified")
            })
}

async fn send_or_edit_inline_keyboard(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    edit_message_id: Option<i32>,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<bool> {
    if let Some(msg_id) = edit_message_id.filter(|&id| id > 0) {
        let edited = ports
            .telegram
            .edit_inline_keyboard(
                &config.bot.bot_token,
                chat_id,
                msg_id,
                text,
                rows,
                SendLane::Interactive,
            )
            .await?;
        if edited.success || is_message_not_modified(&edited) {
            return Ok(true);
        }
    }

    let sent = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            rows,
            SendLane::Interactive,
        )
        .await?;
    if sent.success {
        if let Some(old_id) = edit_message_id.filter(|&id| id > 0 && Some(id) != sent.message_id) {
            let _ = ports
                .telegram
                .remove_inline_keyboard(
                    &config.bot.bot_token,
                    chat_id,
                    old_id,
                    SendLane::Interactive,
                )
                .await;
        }
        return Ok(true);
    }

    Ok(false)
}
