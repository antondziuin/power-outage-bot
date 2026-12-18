//! Complete 10-step `SetupSession` FSM, setup quota check, callback view-revision guards,
//! catalog loading (Data API & collector), fuzzy Ukrainian search, paginated house picker,
//! channel `/link <code>` handling, and atomic subscription finalization / address editing.
//!
//! Ported from `HostedService.cs`, `SetupQuota.cs`, `SetupCallbackGuards.cs`,
//! `SetupFlowTransitionHelper.cs`, `PublicationPersistence.cs`, and `PublicationFlow.cs`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use chrono::Utc;

use dtek_core::auth::TelegramWebAppLaunchToken;
use dtek_core::comparers::compare_house_numbers;
use dtek_core::models::{
    BotDataApiBinding, ChannelSubscriptionState, DtekAddressLookupRequest, DtekDataApiSubscription,
    DtekDataApiSubscriptionCreate, SetupSessionState, SetupStep, TelegramChatDto,
    TelegramMessageDto,
};
use dtek_core::regions::{is_oe_region, source_id_for_region};
use dtek_core::text::{suggest_values, suggest_values_prefer_contains};

use crate::data_api::data_api_failure_text;
use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::data_api_settlement;
use crate::fsm::helpers::{
    answer_callback_query_safe, build_address_label_exact, build_channel_display_name,
    confirmed_setup_address_lines, contains_ci, data_api_address_matches, data_api_enabled,
    ensure_bot_user_id, find_existing_publication, format_group_value_for_ui, is_new_webapp_setup,
    is_setup_street_missing, is_setup_web_app_enabled, leave_all_groups_mode, ordered_regions,
    publication_line_identity, queue_interactive_sync, remember_owner_notified_sync_error,
    requires_city, resolve_data_api_catalog_value, resolve_setup_webapp_button_text,
    retire_inline_controls, save_publication_state_atomic, save_state_snapshot,
    send_interactive_sync_notice, send_navigation_failure, send_or_edit_inline_keyboard,
    send_private_text_safe, supports_dtek_house_outage_notifications, try_delete_message_silently,
    try_resolve_channel_input, try_resolve_exact_catalog_value, try_resolve_region, uses_data_api,
    validate_channel_access, webapp_url_build, webapp_url_with_query_flag, SetupAddressLine,
    HOUSE_BUTTONS_PER_ROW, HOUSE_PAGE_SIZE, MIN_ADDRESS_SEARCH_LENGTH, SHARED_MANAGE_PAGE_SIZE,
    SUGGESTION_LIMIT,
};
use crate::fsm::manage::{
    render_legacy_manage_list, render_manage_chat_actions, try_prepare_owned_address_edit,
};
use crate::fsm::navigation::{
    close_setup_session, delete_setup_webapp_prompt, retire_post_appearance_launches,
    send_main_menu,
};
use crate::fsm::webapp::{
    apply_setup_preferences, is_pending_private_webapp_submission, is_webapp_private_setup,
    private_setup_fingerprint,
};
use crate::labels::{
    fit_address_button_label, fit_button_label_keeping_end, pack_choice_button_rows,
    BUTTON_LABEL_MAX_LENGTH,
};
use crate::outage_text::{
    build_group_label_with_line, build_group_only_address_label, build_manual_group_label,
};
use crate::parsing::{
    sanitize_for_telegram_html, should_apply_edited_address,
    should_return_to_group_only_from_channel, try_extract_channel_link_code,
    try_normalize_manual_group_key, try_parse_setup_callback_data,
    try_read_current_setup_view_payload, ALL_GROUPS_SENTINEL,
};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, SendLane};
use crate::state::{resolve_message_thread_id, resolve_message_thread_name, BotRuntimeState};

// ── Pure Session & View Helpers ──────────────────────────────────────────────

#[must_use]
pub fn get_active_setup_callback_message_id(session: &SetupSessionState) -> Option<i32> {
    if let Some(id) = session.setup_wizard_message_id.filter(|&v| v > 0) {
        return Some(id);
    }
    match session.step {
        SetupStep::AwaitHouse => session.house_keyboard_message_id.filter(|&v| v > 0),
        SetupStep::AwaitChannel => session.await_channel_message_id.filter(|&v| v > 0),
        _ => None,
    }
}

#[must_use]
pub fn is_setup_callback_action_current(session: &SetupSessionState, action: &str) -> bool {
    if matches!(action, "back" | "cancel") {
        return true;
    }
    if session.group_only_setup && !matches!(action, "region" | "group" | "channel") {
        return false;
    }
    match action {
        "region" => session.step == SetupStep::AwaitRegion,
        "mode" => session.step == SetupStep::AwaitRegionMode,
        "city" => session.step == SetupStep::AwaitCity,
        "street" => session.step == SetupStep::AwaitStreet,
        "house" | "house_page" => session.step == SetupStep::AwaitHouse,
        "confirm" => session.step == SetupStep::AwaitAddressConfirmation,
        "group" => session.step == SetupStep::AwaitGroupOnly,
        "group_confirm" => session.step == SetupStep::AwaitAddressGroupConfirmation,
        "group_pick" => session.step == SetupStep::AwaitAddressGroupSelection,
        "channel" => session.step == SetupStep::AwaitChannel,
        "fallback" => session.step == SetupStep::AwaitRegion && !session.use_chat_fallback_mode,
        _ => false,
    }
}

#[must_use]
pub fn group_only_setup_has_address(session: &SetupSessionState) -> bool {
    session.group_only_setup
        && (session
            .city
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || session
                .street
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || session
                .house
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || !session.editing_subscription_id.trim().is_empty())
}

fn clear_address_candidates(session: &mut SetupSessionState) {
    session.city_candidates.clear();
    session.street_candidates.clear();
    session.house_candidates.clear();
    session.city_catalog.clear();
    session.street_catalog.clear();
    session.street_catalog_key.clear();
    session.house_catalog.clear();
    session.house_catalog_key.clear();
    session.house_filter_query.clear();
    session.house_page_index = 0;
    session.house_keyboard_message_id = None;
    session.await_channel_message_id = None;
}

fn build_setup_cancel_button_text(session: &SetupSessionState) -> &'static str {
    if session.editing_subscription_id.trim().is_empty() {
        "❌ Скасувати налаштування"
    } else {
        "❌ Скасувати редагування"
    }
}

fn build_setup_navigation_rows(session: &SetupSessionState) -> Vec<Vec<InlineButton>> {
    let mut rows = Vec::new();
    if session.step != SetupStep::AwaitRegion {
        rows.push(vec![InlineButton::callback("⬅️ Назад", "setup:back:now")]);
    }
    rows.push(vec![InlineButton::callback(
        build_setup_cancel_button_text(session),
        "setup:cancel:now",
    )]);
    rows
}

const RECEIVE_HERE_BUTTON: &str = "👤 Отримувати тут";

// Keep an explicit Mini App destination on retries, just as for assistant setup.
// Older forms and the in-chat wizard still offer both choices.
fn setup_destination(session: &SetupSessionState) -> &str {
    if is_new_webapp_setup(session) {
        match session
            .web_app_preferences
            .as_ref()
            .map(|prefs| prefs.destination.as_str())
        {
            Some("private") => return "private",
            Some("chat") => return "channel",
            _ => {}
        }
    }
    &session.assistant_address_target
}

fn build_await_channel_navigation_rows(session: &SetupSessionState) -> Vec<Vec<InlineButton>> {
    let mut rows = Vec::new();
    let destination = setup_destination(session);
    if destination != "channel" {
        rows.push(vec![InlineButton::callback(
            if destination == "private" {
                "🔄 Спробувати ще раз"
            } else {
                RECEIVE_HERE_BUTTON
            },
            "setup:channel:private",
        )]);
    }
    if !session.editing_subscription_id.is_empty() {
        rows.push(vec![InlineButton::callback(
            "❌ Скасувати зміну чату",
            "setup:cancel:now",
        )]);
    } else {
        rows.extend(build_setup_navigation_rows(session));
    }
    rows
}

fn build_setup_search_hint(session: &SetupSessionState) -> &'static str {
    if !session.use_chat_fallback_mode {
        return "";
    }
    if matches!(
        session.step,
        SetupStep::AwaitCity | SetupStep::AwaitStreet | SetupStep::AwaitHouse
    ) {
        "Пошук: можна надіслати текст у чат, щоб відфільтрувати варіанти."
    } else {
        ""
    }
}

fn build_setup_wizard_text(session: &SetupSessionState, text: &str) -> String {
    let body = text.trim();
    let hint = build_setup_search_hint(session);
    if hint.is_empty() {
        body.to_string()
    } else if body.is_empty() {
        hint.to_string()
    } else {
        format!("{hint}\n\n{body}")
    }
}

fn build_candidates_prompt(
    header: &str,
    choices: &[String],
    include_list: bool,
    footer_text: Option<&str>,
) -> String {
    let mut out = String::new();
    let norm_header = header.trim();
    if !norm_header.is_empty() {
        out.push_str(norm_header);
        out.push('\n');
    }
    if include_list {
        for (i, choice) in choices.iter().enumerate() {
            out.push_str(&format!("{}. {choice}\n", i + 1));
        }
    }
    let norm_footer = footer_text
        .unwrap_or("Натисніть кнопку в повідомленні або уточніть текст.")
        .trim();
    if !norm_footer.is_empty() && norm_header != norm_footer {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(norm_footer);
    }
    out.trim().to_string()
}

/// Increments `session.setup_view_revision` and tags every `setup:` callback button with `|r<N>`
/// (`CallbackFreshness.cs:184-198`).
pub fn prepare_setup_view_callbacks(
    session: &mut SetupSessionState,
    rows: &[Vec<InlineButton>],
) -> Vec<Vec<InlineButton>> {
    session.setup_view_revision = if session.setup_view_revision == i64::MAX {
        1
    } else {
        session.setup_view_revision + 1
    };
    session.updated_at_utc = Utc::now();
    let suffix = format!("|r{}", session.setup_view_revision);

    rows.iter()
        .map(|row| {
            row.iter()
                .map(|btn| match btn {
                    InlineButton::Callback { text, data } if data.starts_with("setup:") => {
                        let base = match data.rfind("|r") {
                            Some(idx) => &data[..idx],
                            None => data.as_str(),
                        };
                        let tagged = format!("{base}{suffix}");
                        InlineButton::Callback {
                            text: text.clone(),
                            data: if tagged.len() <= 64 {
                                tagged
                            } else {
                                data.clone()
                            },
                        }
                    }
                    other => other.clone(),
                })
                .collect()
        })
        .collect()
}

fn get_setup_region_context(
    session: &SetupSessionState,
    config: &BotRuntimeConfig,
) -> Option<(String, String, bool)> {
    let region_id = session.region_id.as_deref()?.trim();
    if region_id.is_empty() {
        return None;
    }
    let source_url = config
        .bot
        .region_sources
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())?;
    let include_city = requires_city(config, region_id);
    Some((region_id.to_string(), source_url, include_city))
}

fn read_session(state: &Rc<RefCell<BotRuntimeState>>, user_id: i64) -> Option<SetupSessionState> {
    state
        .borrow()
        .persistent
        .setup_sessions
        .get(&user_id.to_string())
        .cloned()
}

fn write_session(state: &Rc<RefCell<BotRuntimeState>>, session: SetupSessionState) {
    state.borrow_mut().upsert_setup_session(session);
}

// ── Setup Wizard Rendering Helpers ───────────────────────────────────────────

async fn send_or_edit_setup_wizard_message(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<bool> {
    let (chat_id, prev_rev, prev_mid, wizard_text, tagged_rows, step) = {
        let mut s = state.borrow_mut();
        let key = user_id.to_string();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&key) else {
            return Ok(false);
        };
        let wizard_text = build_setup_wizard_text(sess, text);
        let prev_rev = sess.setup_view_revision;
        let tagged = prepare_setup_view_callbacks(sess, rows);
        let out = (
            sess.chat_id,
            prev_rev,
            sess.setup_wizard_message_id,
            wizard_text,
            tagged,
            sess.step,
        );
        s.state_dirty = true;
        out
    };

    let delivered = crate::fsm::helpers::send_or_edit_inline_keyboard_result(
        state,
        ports,
        config,
        chat_id,
        prev_mid,
        &wizard_text,
        &tagged_rows,
    )
    .await?;

    if delivered.delivered {
        let delivered_id = delivered.message_id.or(prev_mid);
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.setup_wizard_message_id = delivered_id;
            sess.house_keyboard_message_id = delivered_id;
            if step == SetupStep::AwaitChannel {
                sess.await_channel_message_id = delivered_id;
            }
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
        return Ok(true);
    }

    // Restore previous revision if delivery failed so already-delivered controls stay valid.
    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.setup_view_revision = prev_rev;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    Ok(false)
}

async fn try_send_inline_navigation_only(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    text: &str,
    navigation_rows: &[Vec<InlineButton>],
) -> BotResult<bool> {
    let rows: Vec<Vec<InlineButton>> = navigation_rows
        .iter()
        .filter(|r| !r.is_empty())
        .cloned()
        .collect();
    if rows.is_empty() {
        return Ok(false);
    }
    send_or_edit_setup_wizard_message(state, ports, config, user_id, text, &rows).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
async fn send_candidate_choices(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    chat_id: i64,
    header: &str,
    choices: &[String],
    callback_factory: impl Fn(usize) -> String,
    navigation_rows: &[Vec<InlineButton>],
    include_list: bool,
    footer_text: Option<&str>,
) -> BotResult<()> {
    let prompt = build_candidates_prompt(header, choices, include_list, footer_text);
    if choices.is_empty() {
        if !try_send_inline_navigation_only(state, ports, config, user_id, &prompt, navigation_rows)
            .await?
        {
            let _ = send_private_text_safe(state, ports, config, chat_id, &prompt, false).await?;
        }
        return Ok(());
    }

    let pairs: Vec<(String, String)> = choices
        .iter()
        .enumerate()
        .map(|(i, label)| {
            (
                fit_button_label_keeping_end(Some(label), BUTTON_LABEL_MAX_LENGTH),
                callback_factory(i),
            )
        })
        .filter(|(_, data)| !data.trim().is_empty())
        .collect();

    if pairs.is_empty() {
        if !try_send_inline_navigation_only(state, ports, config, user_id, &prompt, navigation_rows)
            .await?
        {
            let _ = send_private_text_safe(state, ports, config, chat_id, &prompt, false).await?;
        }
        return Ok(());
    }

    let mut rows: Vec<Vec<InlineButton>> = pack_choice_button_rows(&pairs)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|(text, data)| InlineButton::callback(text, data))
                .collect()
        })
        .collect();
    for nav_row in navigation_rows {
        if !nav_row.is_empty() {
            rows.push(nav_row.clone());
        }
    }

    if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &prompt, &rows).await? {
        let _ = send_private_text_safe(state, ports, config, chat_id, &prompt, false).await?;
    }
    Ok(())
}

// ── Setup Quota Check (`SetupQuota.cs`) ──────────────────────────────────────

fn shared_address_button_text(row: &DtekDataApiSubscription) -> String {
    let label = if !row.label.trim().is_empty() {
        row.label.trim().to_string()
    } else {
        fit_address_button_label(
            (!row.settlement.trim().is_empty()).then_some(row.settlement.as_str()),
            Some(&row.street),
            Some(&row.building),
            BUTTON_LABEL_MAX_LENGTH,
        )
    };
    fit_button_label_keeping_end(Some(&label), BUTTON_LABEL_MAX_LENGTH.saturating_sub(2))
}

async fn try_stop_new_setup_at_address_limit(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    editing_subscription_id: Option<&str>,
    manage_return_list_page: i32,
) -> BotResult<bool> {
    if !data_api_enabled(ports, config) {
        return Ok(false);
    }

    if let Some(edit_id) = editing_subscription_id.filter(|s| !s.trim().is_empty()) {
        let editing = {
            let s = state.borrow();
            s.persistent
                .subscriptions
                .get(edit_id)
                .filter(|sub| sub.owner_user_id == user_id)
                .cloned()
        };
        if let Some(editing) = editing {
            return try_prepare_owned_address_edit(
                state,
                ports,
                config,
                chat_id,
                user_id,
                &editing,
                manage_return_list_page,
            )
            .await;
        }
    }

    let Some(api) = &ports.data_api else {
        return Ok(false);
    };

    let mut notice: Option<String> = None;
    let mut address_limit_reached = false;
    let mut saved: Vec<DtekDataApiSubscription> = Vec::new();
    let mut more_saved = false;

    match api.get_subscriptions(user_id, 0, 100).await {
        Ok(page) => {
            if !page.user.enabled {
                notice = Some(
                    "Додавання адрес тимчасово недоступне для вашого облікового запису. Зверніться до адміністратора."
                        .to_string(),
                );
            } else if page.user.address_count >= page.user.address_limit {
                address_limit_reached = true;
                notice = Some(format!(
                    "Досягнуто ліміту адрес: {} із {}.\n\n\
Видаліть непотрібну адресу в /manage або використайте збережену для іншого чату. \
Призупинені адреси також займають місце.",
                    page.user.address_count, page.user.address_limit
                ));
                saved = page
                    .subscriptions
                    .into_iter()
                    .filter(|row| {
                        config
                            .bot
                            .region_sources
                            .keys()
                            .any(|r| source_id_for_region(r) == Some(row.source_id.as_str()))
                    })
                    .collect();
                more_saved = saved.len() > SHARED_MANAGE_PAGE_SIZE || page.next_offset.is_some();
            }
        }
        Err(crate::error::BotLogicError::DataApi {
            status_code: Some(404),
            ..
        }) => {
            return Ok(false);
        }
        Err(_) => {
            notice = Some(
                "Не вдалося перевірити можливість додавання адреси. Спробуйте /setup ще раз за хвилину. \
Ваші наявні підписки продовжують працювати."
                    .to_string(),
            );
        }
    }

    let Some(notice_text) = notice else {
        return Ok(false);
    };

    {
        let mut s = state.borrow_mut();
        if s.persistent
            .setup_sessions
            .remove(&user_id.to_string())
            .is_some()
        {
            s.state_dirty = true;
        }
    }

    let _ = send_private_text_safe(state, ports, config, chat_id, &notice_text, true).await?;

    if address_limit_reached {
        let mut text =
            String::from("Можна обрати графік лише за групою або керувати збереженими адресами.");
        let mut rows: Vec<Vec<InlineButton>> = Vec::new();
        if !saved.is_empty() {
            text.push_str("\n\nЩоб підключити іншу лінію живлення будинку або інший чат для вже збереженої адреси, оберіть її нижче — нове місце для цього не потрібне.");
            for row in saved.iter().take(SHARED_MANAGE_PAGE_SIZE) {
                rows.push(vec![InlineButton::callback(
                    format!("➕ {}", shared_address_button_text(row)),
                    format!("shared:bind:{}|0", row.id),
                )]);
            }
            if more_saved {
                text.push_str("\nУсі адреси доступні в «☰ Ще» → «📍 Збережені адреси».");
            }
        }
        rows.push(vec![InlineButton::callback(
            "⚡ Обрати лише групу",
            "quota:group",
        )]);
        rows.push(vec![InlineButton::callback(
            "📊 Всі групи регіону",
            "quota:allgroups",
        )]);
        rows.push(vec![InlineButton::callback(
            crate::parsing::MAIN_MENU_SAVED_BUTTON,
            "shared:list:0",
        )]);
        let _ =
            send_or_edit_inline_keyboard(state, ports, config, chat_id, None, &text, &rows).await?;
    }

    Ok(true)
}

// ── Start Setup & WebApp Primary (`HostedService.cs:2439-2688`) ──────────────

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
pub async fn start_setup(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    editing_subscription_id: Option<&str>,
    setup_wizard_message_id: Option<i32>,
    manage_return_list_page: i32,
) -> BotResult<()> {
    start_setup_mode(
        state,
        ports,
        config,
        chat_id,
        user_id,
        editing_subscription_id,
        setup_wizard_message_id,
        manage_return_list_page,
        false,
    )
    .await
}

pub(super) async fn start_known_group_setup(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<()> {
    start_setup_mode(state, ports, config, user_id, user_id, None, None, 0, true).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Shared private-chat wizard setup"
)]
async fn start_setup_mode(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    editing_subscription_id: Option<&str>,
    setup_wizard_message_id: Option<i32>,
    manage_return_list_page: i32,
    group_only_setup: bool,
) -> BotResult<()> {
    let norm_edit_id = editing_subscription_id
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    if !group_only_setup
        && try_stop_new_setup_at_address_limit(
            state,
            ports,
            config,
            chat_id,
            user_id,
            (!norm_edit_id.is_empty()).then_some(norm_edit_id.as_str()),
            manage_return_list_page,
        )
        .await?
    {
        return Ok(());
    }

    close_setup_session(
        state,
        ports,
        config,
        chat_id,
        user_id,
        setup_wizard_message_id.unwrap_or(0),
        false,
    )
    .await?;

    let editing_channel_chat_id = if !norm_edit_id.is_empty() {
        state
            .borrow()
            .persistent
            .subscriptions
            .get(&norm_edit_id)
            .filter(|sub| sub.owner_user_id == user_id)
            .map(|sub| sub.channel_chat_id.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };

    let webapp_on = !group_only_setup && is_setup_web_app_enabled(ports, config);
    let session = SetupSessionState {
        user_id,
        chat_id,
        step: SetupStep::AwaitRegion,
        group_only_setup,
        use_chat_fallback_mode: !webapp_on,
        editing_subscription_id: norm_edit_id,
        editing_channel_chat_id,
        manage_return_list_page: manage_return_list_page.max(0),
        setup_wizard_message_id,
        house_keyboard_message_id: setup_wizard_message_id,
        updated_at_utc: Utc::now(),
        ..SetupSessionState::default()
    };
    write_session(state, session);

    let regions = ordered_regions(ports, config);
    if regions.is_empty() {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Список регіонів поки недоступний. Спробуйте пізніше.",
            false,
        )
        .await?;
    } else if webapp_on {
        if !config.bot.setup_web_app_authentication_enabled {
            let _ = render_setup_webapp_primary(state, ports, config, user_id, None).await?;
        }
        try_send_setup_webapp_button(state, ports, config, user_id).await?;
    } else {
        render_region_selection(state, ports, config, user_id, None).await?;
    }
    Ok(())
}

async fn render_setup_webapp_primary(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    web_app_url: Option<&str>,
) -> BotResult<bool> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(false);
    };
    let mut text = if session.editing_channel_chat_id.trim().is_empty() {
        String::from("✨ Налаштуємо графіки для вас\n\n")
    } else {
        String::from("Редагування адреси чату\n\n")
    };
    if config.bot.setup_web_app_authentication_enabled {
        text.push_str("Відкрийте майстер кнопкою нижче. Він допоможе обрати адресу й налаштувати графіки крок за кроком.\n");
    } else {
        text.push_str("Відкрийте майстер кнопкою під полем вводу. Він допоможе обрати адресу й налаштувати графіки крок за кроком.\n");
    }
    text.push_str("Для себе можна отримувати графіки просто тут, у чаті з ботом.");

    let mut rows: Vec<Vec<InlineButton>> = Vec::new();
    if let Some(url) = web_app_url {
        rows.push(vec![InlineButton::web_app(
            resolve_setup_webapp_button_text(&session, config),
            url,
        )]);
    }
    rows.push(vec![InlineButton::callback(
        "⌨️ Налаштувати в чаті",
        "setup:fallback:chat",
    )]);
    rows.extend(build_setup_navigation_rows(&session));

    if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &text, &rows).await? {
        let _ = send_private_text_safe(state, ports, config, session.chat_id, &text, false).await?;
        return Ok(false);
    }
    Ok(true)
}

async fn try_send_setup_webapp_button(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.group_only_setup || !is_setup_web_app_enabled(ports, config) {
        return Ok(());
    }
    let raw_url = config.bot.setup_web_app_url.trim();
    let Ok(parsed_url) = url::Url::parse(raw_url) else {
        if config.bot.setup_web_app_authentication_enabled {
            let _ = render_setup_webapp_primary(state, ports, config, user_id, None).await?;
        }
        return Ok(());
    };
    if !matches!(parsed_url.scheme(), "https" | "http") {
        if config.bot.setup_web_app_authentication_enabled {
            let _ = render_setup_webapp_primary(state, ports, config, user_id, None).await?;
        }
        return Ok(());
    }

    let url_with_addr = webapp_url_with_query_flag(
        raw_url,
        "addressOnly",
        should_apply_edited_address(Some(&session.editing_subscription_id)),
    )
    .unwrap_or_else(|_| raw_url.to_string());
    let url_with_hints =
        webapp_url_with_query_flag(&url_with_addr, "wizard", is_new_webapp_setup(&session))
            .unwrap_or(url_with_addr);

    let prev_mid = session.setup_web_app_message_id;
    let launch_id = TelegramWebAppLaunchToken::new_launch_id();
    let (launch_url, effective_launch_id) = match webapp_url_build(
        &url_with_hints,
        &config.bot.bot_token,
        session.user_id,
        None,
        Some(&launch_id),
        Utc::now(),
    ) {
        Ok(u) => (u, launch_id),
        Err(_) => (url_with_hints, String::new()),
    };

    let (sent, msg_id) = if config.bot.setup_web_app_authentication_enabled {
        let ok =
            render_setup_webapp_primary(state, ports, config, user_id, Some(&launch_url)).await?;
        let mid = read_session(state, user_id).and_then(|s| s.setup_wizard_message_id);
        (ok, mid)
    } else {
        let rows = vec![vec![InlineButton::web_app(
            resolve_setup_webapp_button_text(&session, config),
            launch_url,
        )]];
        let res = ports
            .telegram
            .send_inline_keyboard(
                &config.bot.bot_token,
                session.chat_id,
                "👇 Відкрийте форму кнопкою під цим повідомленням і виберіть адресу.",
                &rows,
                SendLane::Interactive,
            )
            .await?;
        (res.success, res.message_id)
    };

    if sent {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.setup_web_app_launch_id = effective_launch_id;
                sess.setup_web_app_launch_consumed = false;
                sess.setup_web_app_message_id = msg_id;
                // Legacy WebApp button is sent as an inline keyboard, never a reply keyboard.
                sess.setup_web_app_keyboard_shown = false;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        save_state_snapshot(state, ports, config).await?;
        if let Some(old_id) = prev_mid.filter(|&id| id > 0 && Some(id) != msg_id) {
            retire_inline_controls(ports, config, session.chat_id, old_id).await;
        }
        return Ok(());
    }

    send_navigation_failure(
        state,
        ports,
        config,
        session.chat_id,
        "Не вдалося відкрити форму. Натисніть «Обрати адресу в чаті» або повторіть /setup.",
    )
    .await
}

pub async fn render_region_selection(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    intro_text: Option<&str>,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let regions = ordered_regions(ports, config);
    if regions.is_empty() {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Список регіонів поки недоступний. Спробуйте пізніше.",
            false,
        )
        .await?;
        return Ok(());
    }

    let mut header = String::new();
    if let Some(intro) = intro_text.map(str::trim).filter(|s| !s.is_empty()) {
        header.push_str(intro);
        header.push_str("\n\n");
    }
    if !session.editing_channel_chat_id.trim().is_empty() {
        header.push_str("Редагування адреси\n");
    }
    header.push_str(if session.setup_manual_group_key == ALL_GROUPS_SENTINEL {
        "Оберіть регіон для графіка всіх груп."
    } else {
        "Оберіть регіон."
    });

    let choices: Vec<String> = regions.iter().map(|(_, disp)| disp.clone()).collect();
    let nav = build_setup_navigation_rows(&session);
    send_candidate_choices(
        state,
        ports,
        config,
        user_id,
        session.chat_id,
        &header,
        &choices,
        |idx| {
            let rid = regions.get(idx).map(|r| r.0.as_str()).unwrap_or("");
            format!("setup:region:{rid}")
        },
        &nav,
        false,
        Some(""),
    )
    .await
}

async fn render_setup_mode_selection(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some(region_id) = session
        .region_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return render_region_selection(state, ports, config, user_id, None).await;
    };

    let region_name = sanitize_for_telegram_html(&config.region_display_name(region_id));
    let oe = is_oe_region(Some(region_id));
    let mut rows: Vec<Vec<InlineButton>> = Vec::new();
    if !oe {
        rows.push(vec![InlineButton::callback(
            "🏠 Вказати адресу",
            "setup:mode:address",
        )]);
    }
    rows.push(vec![InlineButton::callback(
        "⚡ Обрати лише групу",
        "setup:mode:group",
    )]);
    rows.push(vec![InlineButton::callback(
        "📊 Всі групи регіону",
        "setup:mode:allgroups",
    )]);
    rows.extend(build_setup_navigation_rows(&session));

    let text = if oe {
        format!("{region_name}\nОберіть одну групу або всі. Пошук за адресою тут недоступний.")
    } else {
        format!(
            "{region_name}\nЯк знайти графік?\nДля сповіщень про аварії в будинку вкажіть адресу."
        )
    };

    if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &text, &rows).await? {
        let _ = send_private_text_safe(state, ports, config, session.chat_id, &text, false).await?;
    }
    Ok(())
}

// ── Catalog Loading ──────────────────────────────────────────────────────────

pub async fn load_region_group_candidates(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    region_id: &str,
) -> Vec<String> {
    if uses_data_api(ports, config, region_id) {
        if let (Some(api), Some(source_id)) = (&ports.data_api, source_id_for_region(region_id)) {
            if let Ok(region) = api.get_region(source_id).await {
                let groups =
                    dtek_core::schedule::active_group_keys(source_id, &region.fact, &region.preset);
                if !groups.is_empty() {
                    return groups;
                }
            }
        }
    }

    let Some(source_url) = config
        .bot
        .region_sources
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        return Vec::new();
    };
    let affiliation = config
        .bot
        .region_affiliations
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
        .map(|(_, v)| v.as_str());
    let base_dir = config.resolved_data_dir();
    match ports
        .collector
        .fetch_region_snapshot(
            region_id,
            &source_url,
            affiliation,
            requires_city(config, region_id),
            &[],
            &config.bot,
            &base_dir,
        )
        .await
    {
        Ok(snap) if snap.success && !snap.schedule_json.trim().is_empty() => {
            let Ok(root) = serde_json::from_str::<serde_json::Value>(&snap.schedule_json) else {
                return Vec::new();
            };
            dtek_core::schedule::active_group_keys(
                source_id_for_region(region_id).unwrap_or_default(),
                &root["fact"],
                &root["preset"],
            )
        }
        _ => Vec::new(),
    }
}

const DATA_API_CATALOG_PAGE_LIMIT: i32 = 100;
const DATA_API_CATALOG_MAX_OFFSET: i32 = 100_000;
const DATA_API_CATALOG_INCOMPLETE_MSG: &str =
    "Не вдалося завантажити довідник повністю. Спробуйте пізніше.";
const DATA_API_PENDING_CATALOG_BUILDINGS_MSG: &str =
    "Завантажуємо будинки цієї вулиці. Повторіть вибір за хвилину.";
const DATA_API_PENDING_SAVE_BUILDINGS_MSG: &str =
    "Завантажуємо будинки цієї вулиці. Повторіть збереження за хвилину; адресу ще не додано.";

fn dedup_ordinal_preserving_order(values: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::with_capacity(values.len());
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        if seen.insert(value.clone()) {
            out.push(value);
        }
    }
    out
}

async fn ensure_city_catalog_loaded(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    region_id: &str,
    source_url: &str,
) -> Result<(), String> {
    if read_session(state, user_id).is_some_and(|s| !s.city_catalog.is_empty()) {
        return Ok(());
    }

    let values = if uses_data_api(ports, config, region_id) {
        if let (Some(api), Some(source_id)) = (&ports.data_api, source_id_for_region(region_id)) {
            let mut all = Vec::new();
            let mut offset = 0;
            loop {
                let page = api
                    .get_settlements(source_id, None, offset, DATA_API_CATALOG_PAGE_LIMIT)
                    .await
                    .map_err(|e| data_api_failure_text(&e).to_string())?;
                all.extend(page.settlements);
                match page.next_offset {
                    Some(next) if next > DATA_API_CATALOG_MAX_OFFSET => {
                        return Err(DATA_API_CATALOG_INCOMPLETE_MSG.to_string());
                    }
                    Some(next) if next > offset => offset = next,
                    _ => break,
                }
            }
            dedup_ordinal_preserving_order(all)
        } else {
            return Err("Data API недоступний".to_string());
        }
    } else {
        let base_dir = config.resolved_data_dir();
        let res = ports
            .collector
            .fetch_cities(region_id, source_url, &config.bot, &base_dir)
            .await
            .map_err(|e| e.to_string())?;
        if !res.success {
            return Err(res.error.unwrap_or_else(|| "невідома помилка".into()));
        }
        res.values
    };

    if values.is_empty() {
        return Err("довідник не містить міст".to_string());
    }

    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.city_catalog = values;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    Ok(())
}

async fn ensure_street_catalog_loaded(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    region_id: &str,
    source_url: &str,
    include_city: bool,
) -> Result<(), String> {
    let city = read_session(state, user_id)
        .and_then(|s| s.city)
        .unwrap_or_default();
    let key = format!(
        "{}|{}|{}",
        region_id.trim().to_uppercase(),
        if include_city {
            city.trim().to_uppercase()
        } else {
            String::new()
        },
        if include_city { "city" } else { "no-city" }
    );
    if read_session(state, user_id)
        .is_some_and(|s| s.street_catalog_key == key && !s.street_catalog.is_empty())
    {
        return Ok(());
    }

    let values = if uses_data_api(ports, config, region_id) {
        if let (Some(api), Some(source_id)) = (&ports.data_api, source_id_for_region(region_id)) {
            let settlement = data_api_settlement(region_id, &city);
            let mut all = Vec::new();
            let mut offset = 0;
            let mut optional_street;
            loop {
                let page = api
                    .get_streets(
                        source_id,
                        settlement,
                        None,
                        offset,
                        DATA_API_CATALOG_PAGE_LIMIT,
                    )
                    .await
                    .map_err(|e| data_api_failure_text(&e).to_string())?;
                optional_street = page.street_optional;
                all.extend(page.streets);
                match page.next_offset {
                    Some(next) if next > DATA_API_CATALOG_MAX_OFFSET => {
                        return Err(DATA_API_CATALOG_INCOMPLETE_MSG.to_string());
                    }
                    Some(next) if next > offset => offset = next,
                    _ => break,
                }
            }
            let deduped = dedup_ordinal_preserving_order(all);
            if deduped.is_empty() && optional_street {
                vec![String::new()]
            } else {
                deduped
            }
        } else {
            return Err("Data API недоступний".to_string());
        }
    } else {
        let base_dir = config.resolved_data_dir();
        let city_opt = include_city.then_some(city.as_str());
        let res = ports
            .collector
            .fetch_streets(region_id, source_url, city_opt, &config.bot, &base_dir)
            .await
            .map_err(|e| e.to_string())?;
        if !res.success {
            return Err(res.error.unwrap_or_else(|| "невідома помилка".into()));
        }
        if include_city {
            res.streets_by_city
                .get(&city)
                .or_else(|| {
                    res.streets_by_city
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&city))
                        .map(|(_, v)| v)
                })
                .cloned()
                .unwrap_or_default()
        } else {
            res.streets_by_city
                .values()
                .flat_map(|v| v.iter().cloned())
                .collect()
        }
    };

    if values.is_empty() {
        return Err("не вдалося визначити вулиці для обраного міста".to_string());
    }

    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.street_catalog = values;
            sess.street_catalog_key = key;
            sess.street_candidates.clear();
            sess.house_candidates.clear();
            sess.house_catalog.clear();
            sess.house_catalog_key.clear();
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    Ok(())
}

async fn ensure_house_catalog_loaded(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    region_id: &str,
    source_url: &str,
    include_city: bool,
) -> Result<(), String> {
    let Some(sess_snap) = read_session(state, user_id) else {
        return Err("сесію втрачено".to_string());
    };
    if is_setup_street_missing(ports, config, &sess_snap) {
        return Err("вулиця не обрана".to_string());
    }
    let city = sess_snap.city.unwrap_or_default();
    let street = sess_snap.street.unwrap_or_default();
    let key = format!(
        "{}|{}|{}|{}",
        region_id.trim().to_uppercase(),
        if include_city {
            city.trim().to_uppercase()
        } else {
            String::new()
        },
        street.trim().to_uppercase(),
        if include_city { "city" } else { "no-city" }
    );
    if sess_snap.house_catalog_key == key && !sess_snap.house_catalog.is_empty() {
        return Ok(());
    }

    let mut unconfirmed_houses: HashSet<String> = HashSet::new();
    let houses = if uses_data_api(ports, config, region_id) {
        if let (Some(api), Some(source_id)) = (&ports.data_api, source_id_for_region(region_id)) {
            let settlement = data_api_settlement(region_id, &city);
            let mut all = Vec::new();
            let mut offset = 0;
            loop {
                let page = api
                    .get_buildings(
                        source_id,
                        settlement,
                        &street,
                        None,
                        offset,
                        DATA_API_CATALOG_PAGE_LIMIT,
                    )
                    .await
                    .map_err(|e| data_api_failure_text(&e).to_string())?;
                if page.pending {
                    let _ = api
                        .create_street_watch(source_id, settlement, &street)
                        .await;
                    return Err(DATA_API_PENDING_CATALOG_BUILDINGS_MSG.to_string());
                }
                all.extend(page.buildings);
                unconfirmed_houses.extend(page.unconfirmed_buildings);
                match page.next_offset {
                    Some(next) if next > DATA_API_CATALOG_MAX_OFFSET => {
                        return Err(DATA_API_CATALOG_INCOMPLETE_MSG.to_string());
                    }
                    Some(next) if next > offset => offset = next,
                    _ => break,
                }
            }
            let mut deduped = dedup_ordinal_preserving_order(all);
            deduped.sort_by(|a, b| compare_house_numbers(a, b));
            deduped
        } else {
            return Err("Data API недоступний".to_string());
        }
    } else {
        let base_dir = config.resolved_data_dir();
        let city_opt = include_city.then_some(city.as_str());
        let res = ports
            .collector
            .fetch_houses(
                region_id,
                source_url,
                city_opt,
                &street,
                &config.bot,
                &base_dir,
            )
            .await
            .map_err(|e| e.to_string())?;
        if !res.success {
            return Err(res.error.unwrap_or_else(|| "невідома помилка".into()));
        }
        res.houses
    };

    {
        let mut s = state.borrow_mut();
        s.remember_data_api_unconfirmed_houses(key.clone(), unconfirmed_houses);
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.house_catalog = houses;
            sess.house_catalog_key = key;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    Ok(())
}

// ── Step Handlers ────────────────────────────────────────────────────────────

async fn prompt_city_selection(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    region_id: &str,
    prompt_header: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some((_, source_url, _)) = get_setup_region_context(&session, config) else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Не вдалося визначити джерело для обраного регіону. Надішліть /setup і повторіть.",
            false,
        )
        .await?;
        return Ok(());
    };

    if let Err(err) =
        ensure_city_catalog_loaded(state, ports, config, user_id, region_id, &source_url).await
    {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Не вдалося отримати довідник міст: {}",
                sanitize_for_telegram_html(&err)
            ),
            false,
        )
        .await?;
        return Ok(());
    }

    let (candidates, nav) = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        sess.city_candidates = sess
            .city_catalog
            .iter()
            .take(SUGGESTION_LIMIT)
            .cloned()
            .collect();
        sess.updated_at_utc = Utc::now();
        let out = (
            sess.city_candidates.clone(),
            build_setup_navigation_rows(sess),
        );
        s.state_dirty = true;
        out
    };

    send_candidate_choices(
        state,
        ports,
        config,
        user_id,
        session.chat_id,
        prompt_header,
        &candidates,
        |idx| format!("setup:city:{}", idx + 1),
        &nav,
        false,
        Some("Оберіть населений пункт кнопкою нижче."),
    )
    .await
}

async fn handle_city_step(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    input: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some((region_id, source_url, _)) = get_setup_region_context(&session, config) else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть.",
            false,
        )
        .await?;
        return Ok(());
    };

    if let Err(err) =
        ensure_city_catalog_loaded(state, ports, config, user_id, &region_id, &source_url).await
    {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Не вдалося отримати довідник міст: {}",
                sanitize_for_telegram_html(&err)
            ),
            false,
        )
        .await?;
        return Ok(());
    }

    let catalog = read_session(state, user_id)
        .map(|s| s.city_catalog)
        .unwrap_or_default();
    let trimmed = input.trim();

    let selected_city = if uses_data_api(ports, config, &region_id) {
        resolve_data_api_catalog_value(&catalog, trimmed)
    } else {
        try_resolve_exact_catalog_value(&catalog, trimmed)
    };
    if let Some(exact_city) = selected_city {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.city = Some(exact_city);
                sess.step = SetupStep::AwaitStreet;
                sess.street = None;
                sess.house = None;
                sess.street_candidates.clear();
                sess.house_candidates.clear();
                sess.street_catalog.clear();
                sess.street_catalog_key.clear();
                sess.house_catalog.clear();
                sess.house_catalog_key.clear();
                sess.house_filter_query.clear();
                sess.house_page_index = 0;
                sess.house_keyboard_message_id = None;
                sess.await_channel_message_id = None;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        return handle_street_step(state, ports, config, user_id, "").await;
    }

    if trimmed.chars().count() < MIN_ADDRESS_SEARCH_LENGTH {
        let (candidates, nav) = {
            let mut s = state.borrow_mut();
            let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
                return Ok(());
            };
            sess.city_candidates = sess
                .city_catalog
                .iter()
                .take(SUGGESTION_LIMIT)
                .cloned()
                .collect();
            sess.updated_at_utc = Utc::now();
            let out = (
                sess.city_candidates.clone(),
                build_setup_navigation_rows(sess),
            );
            s.state_dirty = true;
            out
        };
        return send_candidate_choices(
            state,
            ports,
            config,
            user_id,
            session.chat_id,
            "Оберіть населений пункт кнопкою нижче.",
            &candidates,
            |idx| format!("setup:city:{}", idx + 1),
            &nav,
            false,
            Some("Оберіть населений пункт кнопкою нижче."),
        )
        .await;
    }

    let suggestions = suggest_values_prefer_contains(
        catalog.iter().map(String::as_str),
        trimmed,
        SUGGESTION_LIMIT,
    );
    if suggestions.is_empty() {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.city_candidates.clear();
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Не знайшов місто. Уточніть назву (наприклад: Буча, Ірпінь, Вишневе).",
            false,
        )
        .await?;
        return Ok(());
    }

    let nav = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        sess.city_candidates = suggestions.clone();
        sess.street_candidates.clear();
        sess.house_candidates.clear();
        sess.updated_at_utc = Utc::now();
        let nav = build_setup_navigation_rows(sess);
        s.state_dirty = true;
        nav
    };

    send_candidate_choices(
        state,
        ports,
        config,
        user_id,
        session.chat_id,
        "Оберіть населений пункт кнопкою нижче.",
        &suggestions,
        |idx| format!("setup:city:{}", idx + 1),
        &nav,
        false,
        Some("Оберіть населений пункт кнопкою нижче."),
    )
    .await
}

async fn handle_street_step(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    input: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some((region_id, source_url, include_city)) = get_setup_region_context(&session, config)
    else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть.",
            false,
        )
        .await?;
        return Ok(());
    };

    if include_city && session.city.as_deref().is_none_or(|c| c.trim().is_empty()) {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.step = SetupStep::AwaitCity;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Спочатку оберіть місто.",
            false,
        )
        .await?;
        return Ok(());
    }

    if let Err(err) = ensure_street_catalog_loaded(
        state,
        ports,
        config,
        user_id,
        &region_id,
        &source_url,
        include_city,
    )
    .await
    {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Не вдалося отримати довідник вулиць: {}",
                sanitize_for_telegram_html(&err)
            ),
            false,
        )
        .await?;
        return Ok(());
    }

    let catalog = read_session(state, user_id)
        .map(|s| s.street_catalog)
        .unwrap_or_default();

    if uses_data_api(ports, config, &region_id)
        && catalog.len() == 1
        && catalog.first().is_some_and(String::is_empty)
    {
        return proceed_to_house_step(
            state,
            ports,
            config,
            user_id,
            "",
            &region_id,
            &source_url,
            include_city,
        )
        .await;
    }

    let trimmed = input.trim();
    let selected_street = if uses_data_api(ports, config, &region_id) {
        resolve_data_api_catalog_value(&catalog, trimmed)
    } else {
        try_resolve_exact_catalog_value(&catalog, trimmed)
    };
    if let Some(exact_street) = selected_street {
        return proceed_to_house_step(
            state,
            ports,
            config,
            user_id,
            &exact_street,
            &region_id,
            &source_url,
            include_city,
        )
        .await;
    }

    if trimmed.chars().count() < MIN_ADDRESS_SEARCH_LENGTH {
        let (candidates, nav) = {
            let mut s = state.borrow_mut();
            let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
                return Ok(());
            };
            sess.street_candidates = sess
                .street_catalog
                .iter()
                .take(SUGGESTION_LIMIT)
                .cloned()
                .collect();
            sess.updated_at_utc = Utc::now();
            let out = (
                sess.street_candidates.clone(),
                build_setup_navigation_rows(sess),
            );
            s.state_dirty = true;
            out
        };
        return send_candidate_choices(
            state,
            ports,
            config,
            user_id,
            session.chat_id,
            "Оберіть вулицю кнопкою нижче.",
            &candidates,
            |idx| format!("setup:street:{}", idx + 1),
            &nav,
            false,
            Some("Оберіть вулицю кнопкою нижче."),
        )
        .await;
    }

    let suggestions = suggest_values(
        catalog.iter().map(String::as_str),
        trimmed,
        SUGGESTION_LIMIT,
    );
    if suggestions.is_empty() {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.street_candidates.clear();
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Не знайшов вулицю. Уточніть запит або спробуйте інше написання.",
            false,
        )
        .await?;
        return Ok(());
    }

    let nav = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        sess.street_candidates = suggestions.clone();
        sess.house_candidates.clear();
        sess.updated_at_utc = Utc::now();
        let nav = build_setup_navigation_rows(sess);
        s.state_dirty = true;
        nav
    };

    send_candidate_choices(
        state,
        ports,
        config,
        user_id,
        session.chat_id,
        "Оберіть вулицю кнопкою нижче.",
        &suggestions,
        |idx| format!("setup:street:{}", idx + 1),
        &nav,
        false,
        Some("Оберіть вулицю кнопкою нижче."),
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
async fn proceed_to_house_step(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    street: &str,
    region_id: &str,
    source_url: &str,
    include_city: bool,
) -> BotResult<()> {
    let chat_id = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        sess.street = Some(street.to_string());
        sess.house = None;
        sess.step = SetupStep::AwaitHouse;
        sess.street_candidates.clear();
        sess.house_candidates.clear();
        sess.house_catalog.clear();
        sess.house_catalog_key.clear();
        sess.house_filter_query.clear();
        sess.house_page_index = 0;
        sess.house_keyboard_message_id = None;
        sess.await_channel_message_id = None;
        sess.updated_at_utc = Utc::now();
        let cid = sess.chat_id;
        s.state_dirty = true;
        cid
    };

    if let Err(err) = ensure_house_catalog_loaded(
        state,
        ports,
        config,
        user_id,
        region_id,
        source_url,
        include_city,
    )
    .await
    {
        let nav = read_session(state, user_id)
            .map(|s| build_setup_navigation_rows(&s))
            .unwrap_or_default();
        let safe_err = sanitize_for_telegram_html(&err);
        let safe_street = sanitize_for_telegram_html(street);
        let msg = if uses_data_api(ports, config, region_id) {
            format!("{safe_err}\n\nНадішліть номер будинку ще раз, щоб повторити перевірку, або оберіть іншу вулицю.")
        } else {
            format!("Обрано вулицю: {safe_street}\n\nНе вдалося підвантажити список будинків ({safe_err}). Оберіть іншу вулицю кнопкою нижче.")
        };
        if !try_send_inline_navigation_only(state, ports, config, user_id, &msg, &nav).await? {
            let _ = send_private_text_safe(state, ports, config, chat_id, &msg, false).await?;
        }
        return Ok(());
    }

    let (count, nav) = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        let mut sorted = sess.house_catalog.clone();
        sorted.sort_by(|a, b| compare_house_numbers(a, b));
        sess.house_candidates = sorted;
        sess.house_page_index = 0;
        sess.updated_at_utc = Utc::now();
        let out = (
            sess.house_candidates.len(),
            build_setup_navigation_rows(sess),
        );
        s.state_dirty = true;
        out
    };

    if count == 0 {
        let msg = format!(
            "Обрано вулицю: {}\n\nНемає доступних будинків для вибору. Оберіть іншу вулицю кнопкою нижче.",
            sanitize_for_telegram_html(street)
        );
        if !try_send_inline_navigation_only(state, ports, config, user_id, &msg, &nav).await? {
            let _ = send_private_text_safe(state, ports, config, chat_id, &msg, false).await?;
        }
        return Ok(());
    }

    show_house_candidates_page(state, ports, config, user_id, 0).await
}

async fn handle_house_step(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    input: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some((region_id, source_url, include_city)) = get_setup_region_context(&session, config)
    else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть.",
            false,
        )
        .await?;
        return Ok(());
    };
    if is_setup_street_missing(ports, config, &session) {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть.",
            false,
        )
        .await?;
        return Ok(());
    }

    if let Err(err) = ensure_house_catalog_loaded(
        state,
        ports,
        config,
        user_id,
        &region_id,
        &source_url,
        include_city,
    )
    .await
    {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Не вдалося перевірити будинок: {}",
                sanitize_for_telegram_html(&err)
            ),
            false,
        )
        .await?;
        return Ok(());
    }

    let catalog = read_session(state, user_id)
        .map(|s| s.house_catalog)
        .unwrap_or_default();
    if catalog.is_empty() {
        let nav = build_setup_navigation_rows(&session);
        let msg = "Для цієї вулиці немає списку будинків. Оберіть іншу вулицю кнопкою нижче.";
        if !try_send_inline_navigation_only(state, ports, config, user_id, msg, &nav).await? {
            let _ =
                send_private_text_safe(state, ports, config, session.chat_id, msg, false).await?;
        }
        return Ok(());
    }

    let trimmed = input.trim();
    if !trimmed.is_empty() {
        let selected_house = if uses_data_api(ports, config, &region_id) {
            resolve_data_api_catalog_value(&catalog, trimmed)
        } else {
            try_resolve_exact_catalog_value(&catalog, trimmed)
        };
        if let Some(exact_house) = selected_house {
            return complete_address_setup(state, ports, config, user_id, &exact_house).await;
        }
        let mut filtered =
            suggest_values(catalog.iter().map(String::as_str), trimmed, catalog.len());
        if !filtered.is_empty() {
            filtered.sort_by(|a, b| compare_house_numbers(a, b));
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.house_filter_query = trimmed.to_string();
                    sess.house_candidates = filtered;
                    sess.house_page_index = 0;
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            return show_house_candidates_page(state, ports, config, user_id, 0).await;
        }
    }

    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            let mut sorted = sess.house_catalog.clone();
            sorted.sort_by(|a, b| compare_house_numbers(a, b));
            sess.house_filter_query.clear();
            sess.house_candidates = sorted;
            sess.house_page_index = 0;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    show_house_candidates_page(state, ports, config, user_id, 0).await
}

/// Renders one 25-item (5-per-row) page of house buttons (`HostedService.cs:4589-4676`).
async fn show_house_candidates_page(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    requested_page_index: i32,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.house_candidates.is_empty() {
        let nav = build_setup_navigation_rows(&session);
        let msg = "Немає варіантів будинку для показу. Оберіть іншу вулицю кнопкою нижче.";
        if !try_send_inline_navigation_only(state, ports, config, user_id, msg, &nav).await? {
            let _ =
                send_private_text_safe(state, ports, config, session.chat_id, msg, false).await?;
        }
        return Ok(());
    }

    let total_pages = session
        .house_candidates
        .len()
        .div_ceil(HOUSE_PAGE_SIZE)
        .max(1) as i32;
    let page_index = requested_page_index.clamp(0, total_pages - 1);
    let page_start = (page_index as usize) * HOUSE_PAGE_SIZE;
    let page_items: Vec<String> = session
        .house_candidates
        .iter()
        .skip(page_start)
        .take(HOUSE_PAGE_SIZE)
        .cloned()
        .collect();

    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.house_page_index = page_index;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }

    let unconfirmed_set: HashSet<String> = if session
        .region_id
        .as_deref()
        .is_some_and(|r| uses_data_api(ports, config, r))
    {
        state
            .borrow()
            .data_api_unconfirmed_house_catalogs
            .get(&session.house_catalog_key)
            .cloned()
            .unwrap_or_default()
    } else {
        HashSet::new()
    };

    let mut rows: Vec<Vec<InlineButton>> = Vec::new();
    let mut row_buf: Vec<InlineButton> = Vec::with_capacity(HOUSE_BUTTONS_PER_ROW);
    for (i, house) in page_items.iter().enumerate() {
        let abs_index = page_start + i + 1;
        let label = if unconfirmed_set.contains(house) {
            format!("{house} (резервний довідник)")
        } else {
            house.clone()
        };
        row_buf.push(InlineButton::callback(
            label,
            format!("setup:house:{abs_index}"),
        ));
        if row_buf.len() == HOUSE_BUTTONS_PER_ROW || i + 1 == page_items.len() {
            rows.push(std::mem::take(&mut row_buf));
        }
    }

    if total_pages > 1 {
        let mut nav_row = Vec::new();
        if page_index > 0 {
            nav_row.push(InlineButton::callback(
                "⬅️",
                format!("setup:house_page:{}", page_index - 1),
            ));
        }
        nav_row.push(InlineButton::callback(
            format!("Сторінка {}/{total_pages}", page_index + 1),
            "setup:noop:house_page",
        ));
        if page_index + 1 < total_pages {
            nav_row.push(InlineButton::callback(
                "➡️",
                format!("setup:house_page:{}", page_index + 1),
            ));
        }
        rows.push(nav_row);
    }

    rows.extend(build_setup_navigation_rows(&session));

    let street_display = sanitize_for_telegram_html(session.street.as_deref().unwrap_or(""));
    let text = format!(
        "Вулиця: {street_display}\nЗнайдено: {}\nОберіть будинок кнопкою нижче.",
        session.house_candidates.len()
    );

    if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &text, &rows).await? {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Не вдалося оновити список будинків. Спробуйте ще раз кнопкою або надішліть /setup.",
            false,
        )
        .await?;
    }
    Ok(())
}

/// Transitions to `AwaitAddressConfirmation` (`HostedService.cs:4103-4119`).
pub async fn complete_address_setup(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    house: &str,
) -> BotResult<()> {
    let mut has_queued_receipt = false;
    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            let api_region = sess
                .region_id
                .as_deref()
                .is_some_and(|r| uses_data_api(ports, config, r));
            let next_house = if api_region {
                house.to_string()
            } else {
                house.trim().to_string()
            };
            if sess.house.as_deref() != Some(next_house.as_str()) {
                sess.binding_shared_address_id = 0;
            }
            sess.house = Some(next_house);
            sess.setup_manual_group_key.clear();
            sess.setup_suggested_group_key.clear();
            sess.setup_line_id.clear();
            sess.setup_line_label.clear();
            sess.step = SetupStep::AwaitAddressConfirmation;
            sess.house_keyboard_message_id = None;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
        if s.active_queued_webapp_receipt.is_some() {
            s.mark_pending_webapp_submission_accepted();
            has_queued_receipt = true;
        }
    }
    if has_queued_receipt {
        save_state_snapshot(state, ports, config).await?;
    }
    send_address_confirmation(state, ports, config, user_id).await
}

async fn send_address_confirmation(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some(region_id) = session
        .region_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Адреса неповна. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(());
    };
    let Some(house) = session.house.as_deref().filter(|s| !s.trim().is_empty()) else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Адреса неповна. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(());
    };
    if is_setup_street_missing(ports, config, &session) {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Адреса неповна. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(());
    }

    let region_name = config.region_display_name(region_id);
    let address_label = build_address_label_exact(
        &region_name,
        session.city.as_deref().unwrap_or(""),
        session.street.as_deref().unwrap_or(""),
        house,
    );

    let mut rows = vec![
        vec![
            InlineButton::callback("✅ Все вірно", "setup:confirm:ok"),
            InlineButton::callback("🏠 Змінити будинок", "setup:confirm:house"),
        ],
        vec![
            InlineButton::callback("🛣 Змінити вулицю", "setup:confirm:street"),
            InlineButton::callback("🔄 Почати спочатку", "setup:confirm:restart"),
        ],
    ];
    rows.extend(build_setup_navigation_rows(&session));

    let text = format!(
        "Перевірте адресу:\n{}\n\nАдреса вірна?",
        sanitize_for_telegram_html(&address_label)
    );
    if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &text, &rows).await? {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!("{text}\n\nНе вдалося показати кнопки. Введіть /setup, щоб повторити."),
            false,
        )
        .await?;
    }
    Ok(())
}

async fn try_resolve_setup_address_group_key(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
) -> Option<String> {
    let (region_id, source_url, include_city) = get_setup_region_context(session, config)?;
    if is_setup_street_missing(ports, config, session) {
        return None;
    }
    let house = session.house.as_deref().filter(|s| !s.trim().is_empty())?;
    let affiliation = config
        .bot
        .region_affiliations
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&region_id))
        .map(|(_, v)| v.as_str());
    let lookup_key = "setup-address-group";
    let lookup = DtekAddressLookupRequest {
        subscription_key: lookup_key.to_string(),
        city: session.city.clone().unwrap_or_default(),
        street: session.street.clone().unwrap_or_default(),
        house: house.to_string(),
    };
    let base_dir = config.resolved_data_dir();
    let snap = ports
        .collector
        .fetch_region_snapshot(
            &region_id,
            &source_url,
            affiliation,
            include_city,
            &[lookup],
            &config.bot,
            &base_dir,
        )
        .await
        .ok()?;
    if !snap.success {
        return None;
    }
    let result = snap.address_results.get(lookup_key)?;
    if !result.success
        || result.disposition != dtek_core::models::DtekAddressLookupDisposition::Normal
        || result.requires_line_selection
        || result.line_count > 1
    {
        return None;
    }
    result
        .group_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(try_normalize_manual_group_key)
}

async fn try_resolve_setup_address_lines(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
) -> Vec<SetupAddressLine> {
    let Some((region_id, _, _)) = get_setup_region_context(session, config) else {
        return Vec::new();
    };
    if is_setup_street_missing(ports, config, session)
        || session.house.as_deref().is_none_or(|h| h.trim().is_empty())
    {
        return Vec::new();
    }

    if uses_data_api(ports, config, &region_id) && session.binding_shared_address_id > 0 {
        if let Some(api) = &ports.data_api {
            if let Ok(row) = api
                .get_subscription(session.user_id, session.binding_shared_address_id)
                .await
            {
                return confirmed_setup_address_lines(&row);
            }
        }
        // A failed lookup must not be replaced by a different, anonymous line.
        return Vec::new();
    }

    if !session.assistant_address_target.is_empty() && uses_data_api(ports, config, &region_id) {
        // The direct scraper is not available in the API-backed worker. Use
        // the same read-only building state as the WebApp, including all lines.
        let (Some(api), Some(source)) = (&ports.data_api, source_id_for_region(&region_id)) else {
            return Vec::new();
        };
        let settlement = data_api_settlement(&region_id, session.city.as_deref().unwrap_or(""));
        let street = session.street.as_deref().unwrap_or("");
        let building = session.house.as_deref().unwrap_or("");
        return match api
            .get_setup_address_state(source, settlement, street, building)
            .await
        {
            Ok(Some(row))
                if row.source_id == source
                    && row.settlement == settlement
                    && row.street == street
                    && row.building == building =>
            {
                confirmed_setup_address_lines(&row)
            }
            _ => Vec::new(),
        };
    }

    if let Some(single_group) = try_resolve_setup_address_group_key(ports, config, session).await {
        return vec![SetupAddressLine {
            id: "1".to_string(),
            label: "Лінія 1".to_string(),
            group_label: build_manual_group_label(&single_group),
            group_key: single_group,
        }];
    }
    Vec::new()
}

async fn send_address_group_confirmation(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<()> {
    show_address_group_confirmation(state, ports, config, user_id, None).await
}

fn setup_line_token(line: &SetupAddressLine) -> String {
    crate::parsing::short_callback_hash(&format!("{}\n{}\n{}", line.id, line.group_key, line.label))
}

fn line_schedule_text(slots: &str) -> String {
    let time = |i: usize| format!("{:02}:{:02}", i / 2, i % 2 * 30);
    let mut ranges = Vec::new();
    for (kind, label) in [(b'1', "планові"), (b'2', "можливі")] {
        let mut from = None;
        let mut periods = Vec::new();
        for (index, slot) in slots.bytes().chain(std::iter::once(b'0')).enumerate() {
            if slot == kind {
                from.get_or_insert(index);
            } else if let Some(start) = from.take() {
                periods.push(format!("{}–{}", time(start), time(index)));
            }
        }
        if !periods.is_empty() {
            ranges.push(format!("{label} {}", periods.join(", ")));
        }
    }
    if ranges.is_empty() {
        "у дописі немає планових відключень".to_string()
    } else {
        ranges.join("; ")
    }
}

async fn show_address_group_confirmation(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    refreshed: Option<Vec<SetupAddressLine>>,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some(region_id) = session
        .region_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Адреса неповна. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(());
    };
    let Some(house) = session.house.as_deref().filter(|s| !s.trim().is_empty()) else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Адреса неповна. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(());
    };
    if is_setup_street_missing(ports, config, &session) {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Адреса неповна. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(());
    }

    let changed = refreshed.is_some();
    let detected_lines = match refreshed {
        Some(lines) => lines,
        None => try_resolve_setup_address_lines(ports, config, &session).await,
    };
    if session.setup_manual_group_key.trim().is_empty() && detected_lines.is_empty() {
        let mut rows = vec![vec![
            InlineButton::callback("Оновити групу", "setup:group_confirm:choose_line"),
            InlineButton::callback("Вказати вручну", "setup:group_confirm:manual"),
        ]];
        rows.extend(build_setup_navigation_rows(&session));
        let notice = "Оператор не підтвердив групу для цієї адреси. Перевірте ще раз або оберіть групу вручну.";
        if !send_or_edit_setup_wizard_message(state, ports, config, user_id, notice, &rows).await? {
            let _ = send_private_text_safe(state, ports, config, session.chat_id, notice, false)
                .await?;
        }
        return Ok(());
    }
    let session = {
        let mut s = state.borrow_mut();
        let mut dirty = false;
        let cloned = if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            if sess.setup_manual_group_key.trim().is_empty()
                && detected_lines.len() > 1
                && !detected_lines.iter().any(|line| {
                    !sess.setup_line_id.trim().is_empty()
                        && line.id == sess.setup_line_id
                        && line.group_key == sess.setup_suggested_group_key
                })
            {
                sess.setup_suggested_group_key.clear();
                sess.setup_line_id.clear();
                sess.setup_line_label.clear();
                dirty = true;
            }
            if let [single] = detected_lines.as_slice() {
                if sess.setup_manual_group_key.trim().is_empty()
                    && sess.setup_suggested_group_key.trim().is_empty()
                {
                    sess.setup_suggested_group_key = single.group_key.clone();
                    sess.setup_line_id = single.id.clone();
                    sess.setup_line_label = single.label.clone();
                    sess.updated_at_utc = Utc::now();
                    dirty = true;
                }
            }
            sess.clone()
        } else {
            return Ok(());
        };
        if dirty {
            s.state_dirty = true;
        }
        cloned
    };

    let region_name = config.region_display_name(region_id);
    let address_label = build_address_label_exact(
        &region_name,
        session.city.as_deref().unwrap_or(""),
        session.street.as_deref().unwrap_or(""),
        house,
    );

    if detected_lines.len() > 1
        && session.setup_manual_group_key.trim().is_empty()
        && session.setup_suggested_group_key.trim().is_empty()
    {
        let now = Utc::now();
        let tz = config.time_zone();
        let groups: Vec<_> = detected_lines
            .iter()
            .map(|line| line.group_key.clone())
            .collect();
        let comparison = dtek_storage::bot_state::line_comparison_slots(
            &config.state_db_path(),
            region_id,
            &groups,
            now,
            tz,
        )
        .await
        .unwrap_or_default();
        let mut multi_text = format!(
            "Перевірте адресу та оберіть лінію:\n{}\n\nБудинок має {} ліній живлення. Порівняйте графіки на {} за останніми дописами.",
            sanitize_for_telegram_html(&address_label), detected_lines.len(), now.with_timezone(&tz).format("%d.%m"),
        );
        for line in detected_lines.iter().take(6) {
            let times = comparison
                .get(&line.group_key)
                .map(|slots| line_schedule_text(slots))
                .unwrap_or_else(|| "свіжого графіка для порівняння немає".into());
            multi_text.push_str(&format!(
                "\n{} · {} — {times}",
                sanitize_for_telegram_html(&line.label),
                sanitize_for_telegram_html(&format_group_value_for_ui(
                    Some(&line.group_key),
                    &line.group_label
                ))
            ));
        }
        multi_text.push_str("\n\nНе знаєте лінію? Звірте групу для своєї квартири з даними оператора або уточніть її в управителя будинку.");
        let mut rows: Vec<Vec<InlineButton>> = detected_lines
            .iter()
            .map(|line| {
                let disp = format!(
                    "{} ({})",
                    line.label,
                    format_group_value_for_ui(Some(&line.group_key), &line.group_label)
                );
                vec![InlineButton::callback(
                    format!("⚡ {disp}"),
                    format!("setup:group_confirm:line:{}", setup_line_token(line)),
                )]
            })
            .collect();
        rows.push(vec![InlineButton::callback(
            "🔀 Вказати іншу групу вручну",
            "setup:group_confirm:manual",
        )]);
        rows.extend(build_setup_navigation_rows(&session));

        if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &multi_text, &rows)
            .await?
        {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                &format!(
                    "{multi_text}\n\nНе вдалося показати кнопки. Введіть /setup, щоб повторити."
                ),
                false,
            )
            .await?;
        }
        return Ok(());
    }

    let selected_group_key = if session.setup_manual_group_key.trim().is_empty() {
        session.setup_suggested_group_key.trim()
    } else {
        session.setup_manual_group_key.trim()
    };
    let mut group_display = if selected_group_key.is_empty() {
        "не визначено".to_string()
    } else {
        format_group_value_for_ui(Some(selected_group_key), "не визначено")
    };
    if session.setup_manual_group_key.trim().is_empty()
        && !session.setup_line_label.trim().is_empty()
        && !contains_ci(Some(&group_display), &session.setup_line_label)
    {
        group_display.push_str(&format!(" ({})", session.setup_line_label.trim()));
    }
    let group_source = if session.setup_manual_group_key.trim().is_empty() {
        "автовизначення"
    } else {
        "вручну"
    };

    let notice = if changed {
        "Група або лінія змінилася. Сповіщення ще не підключено.\n"
    } else {
        ""
    };
    let editing = !session.editing_subscription_id.is_empty();
    let (question, confirm) = if editing {
        ("Змінити адресу для цього чату?", "✅ Змінити адресу")
    } else {
        ("Адреса та група правильні?", "✅ Підтвердити")
    };
    let text = format!(
        "{notice}{}\nГрупа {} ({group_source})\n\n{question}",
        sanitize_for_telegram_html(&address_label),
        sanitize_for_telegram_html(&group_display)
    );
    let mut rows = vec![vec![
        InlineButton::callback(confirm, "setup:group_confirm:ok"),
        InlineButton::callback("🔀 Інша група", "setup:group_confirm:manual"),
    ]];
    if detected_lines.len() > 1 {
        rows.push(vec![InlineButton::callback(
            "⚡ Змінити лінію",
            "setup:group_confirm:choose_line",
        )]);
    }
    rows.extend(build_setup_navigation_rows(&session));

    if !send_or_edit_setup_wizard_message(state, ports, config, user_id, &text, &rows).await? {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!("{text}\n\nНе вдалося показати кнопки. Введіть /setup, щоб повторити."),
            false,
        )
        .await?;
    }
    Ok(())
}

async fn show_group_picker(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    input: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some(region_id) = session
        .region_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть.",
            false,
        )
        .await?;
        return Ok(());
    };

    let action = match session.step {
        SetupStep::AwaitGroupOnly => "group",
        SetupStep::AwaitAddressGroupSelection => "group_pick",
        _ => return Ok(()),
    };
    let mut groups = load_region_group_candidates(ports, config, region_id).await;
    if groups.is_empty() {
        let nav = build_setup_navigation_rows(&session);
        let msg = "Список груп поки недоступний. Спробуйте пізніше або поверніться назад.";
        if try_send_inline_navigation_only(state, ports, config, user_id, msg, &nav).await? {
            // The old confirmation is no longer on screen. Back must go to the
            // region picker even if the group catalog stays unavailable.
            store_group_choices(state, user_id, Vec::new());
        } else {
            let _ =
                send_private_text_safe(state, ports, config, session.chat_id, msg, false).await?;
        }
        return Ok(());
    }

    let query = input.trim();
    if !query.is_empty() {
        // A complete number (8.1) must not also select 18.1, 28.1 and 38.1.
        if let Some(key) = crate::parsing::normalize_region_group(region_id, query) {
            groups.retain(|group| group.eq_ignore_ascii_case(&key));
        } else {
            groups.retain(|group| contains_ci(Some(group), query));
        }
    }
    if groups.is_empty() {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Групу не знайдено. Уточніть номер або натисніть «Назад».",
            false,
        )
        .await?;
        return Ok(());
    }

    let mut rows = Vec::new();
    let mut row = Vec::new();
    for (i, key) in groups.iter().enumerate() {
        let label = format_group_value_for_ui(Some(key), key);
        let compact = label.chars().count() <= 5;
        if !compact && !row.is_empty() {
            rows.push(std::mem::take(&mut row));
        }
        row.push(InlineButton::callback(
            fit_button_label_keeping_end(Some(&label), BUTTON_LABEL_MAX_LENGTH),
            format!("setup:{action}:{}", i + 1),
        ));
        if row.len() == 4 || !compact {
            rows.push(std::mem::take(&mut row));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows.extend(build_setup_navigation_rows(&session));
    let region_name = sanitize_for_telegram_html(&config.region_display_name(region_id));
    let prompt = format!("{region_name}\nОберіть групу або надішліть номер для пошуку.");
    if send_or_edit_setup_wizard_message(state, ports, config, user_id, &prompt, &rows).await? {
        // A failed edit leaves the previous keyboard active. Only replace its
        // index-to-key mapping once Telegram has accepted the new keyboard.
        store_group_choices(state, user_id, groups);
    } else {
        let _ =
            send_private_text_safe(state, ports, config, session.chat_id, &prompt, false).await?;
    }
    Ok(())
}

fn store_group_choices(state: &Rc<RefCell<BotRuntimeState>>, user_id: i64, groups: Vec<String>) {
    let mut s = state.borrow_mut();
    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
        if sess.group_only_setup && !sess.assistant_address_target.is_empty() {
            sess.setup_manual_group_key.clear();
        }
        sess.group_candidates = groups;
        s.state_dirty = true;
    }
}

pub(super) async fn start_chat_move(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    sub: &ChannelSubscriptionState,
    message_id: Option<i32>,
    page: i32,
) -> BotResult<()> {
    let uid = sub.owner_user_id;
    close_setup_session(
        state,
        ports,
        config,
        uid,
        uid,
        message_id.unwrap_or(0),
        false,
    )
    .await?;
    let binding = state
        .borrow()
        .data_api_saved_bindings
        .get(&sub.subscription_id)
        .map_or(0, |b| b.user_subscription_id);
    let session = SetupSessionState {
        user_id: uid,
        chat_id: uid,
        step: SetupStep::AwaitChannel,
        editing_subscription_id: sub.subscription_id.clone(),
        editing_channel_chat_id: sub.channel_chat_id.clone(),
        setup_wizard_message_id: message_id,
        manage_return_list_page: page,
        use_chat_fallback_mode: true,
        binding_shared_address_id: binding,
        region_id: Some(sub.region_id.clone()),
        city: Some(sub.city.clone()),
        street: Some(sub.street.clone()),
        house: Some(sub.house.clone()),
        setup_line_id: sub.selected_line_id.clone(),
        setup_manual_group_key: if sub.is_all_groups_subscription {
            ALL_GROUPS_SENTINEL.to_string()
        } else {
            sub.manual_group_key.clone().unwrap_or_default()
        },
        setup_suggested_group_key: sub.group_key.clone().unwrap_or_default(),
        updated_at_utc: Utc::now(),
        ..SetupSessionState::default()
    };
    write_session(state, session);
    move_to_await_channel_step(state, ports, config, uid).await
}

fn channel_prompt(session: &SetupSessionState, config: &BotRuntimeConfig, code: &str) -> String {
    let region = session
        .region_id
        .as_deref()
        .map(|id| config.region_display_name(id))
        .unwrap_or_default();
    let key = if session.setup_manual_group_key.trim().is_empty() {
        session.setup_suggested_group_key.trim()
    } else {
        session.setup_manual_group_key.trim()
    };
    let group = if key == ALL_GROUPS_SENTINEL {
        "Усі групи".to_string()
    } else {
        build_manual_group_label(key)
    };
    let selection = [region.as_str(), group.as_str()]
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let mut text = String::new();
    if !selection.is_empty() {
        text.push_str(&sanitize_for_telegram_html(&selection));
        text.push('\n');
    }
    let moving = !session.editing_subscription_id.is_empty();
    if moving {
        text.push_str("Новий чат замінить попередній. Сповіщення й тихі години збережуться, оформлення стане стандартним.\n\n");
    }
    match setup_destination(session) {
        "private" => {
            text.push_str(
                "Не вдалося завершити підключення тут. Повторіть спробу або поверніться до вибору.",
            );
            return text;
        }
        "channel" => text.push_str("Підключіть канал або групу\n\n"),
        _ => text.push_str("Куди надсилати графік?\n\n"),
    }
    text.push_str(&format!(
        "Для каналу чи групи ви маєте бути адміністратором. Додайте бота в канал адміністратором, у групу — з правом писати.\n\n\
Надішліть <code>/link {code}</code> у чат чи тему або перешліть сюди допис із каналу."
    ));
    if session
        .house
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        let prefs = session.web_app_preferences.as_ref();
        let visibility = if moving {
            "У новому чаті адресу буде приховано."
        } else if prefs.is_some_and(|p| p.show_address_line == Some(true)) {
            if prefs.is_some_and(|p| p.custom_address_text.is_some()) {
                "Замість адреси в дописах буде ваша назва."
            } else {
                "У дописах буде видно повну адресу."
            }
        } else {
            "У нових каналах і групах адресу буде приховано."
        };
        text.push_str("\n\n");
        text.push_str(visibility);
    }
    text
}

/// Transitions setup into `AwaitChannel`, issues a 6-digit link code, saves state,
/// and auto-completes if the user chose private-chat destination in the WebApp
/// (`HostedService.cs:4518-4587`).
pub async fn move_to_await_channel_step(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<()> {
    let (chat_id, channel_link_code) = {
        let mut s = state.borrow_mut();
        let code = s.generate_channel_link_code();
        let active_receipt = s.active_queued_webapp_receipt.clone();
        let key = user_id.to_string();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&key) else {
            return Ok(());
        };
        sess.step = SetupStep::AwaitChannel;
        if setup_destination(sess) == "private" {
            sess.channel_link_code.clear();
        } else {
            sess.channel_link_code.clone_from(&code);
        }
        sess.city_candidates.clear();
        sess.street_candidates.clear();
        sess.house_candidates.clear();
        sess.group_candidates.clear();
        sess.city_catalog.clear();
        sess.street_catalog.clear();
        sess.street_catalog_key.clear();
        sess.house_catalog.clear();
        sess.house_catalog_key.clear();
        sess.house_filter_query.clear();
        sess.house_page_index = 0;
        sess.house_keyboard_message_id = None;
        sess.updated_at_utc = Utc::now();

        let mark_now = if is_webapp_private_setup(sess) {
            if let Some(ref receipt) = active_receipt {
                if receipt.user_id == sess.user_id
                    && receipt.launch_id == sess.setup_web_app_launch_id
                {
                    let fp = private_setup_fingerprint(sess, &receipt.payload_hash);
                    if let Some(ref mut prefs) = sess.web_app_preferences {
                        prefs.pending_private_setup_fingerprint = Some(fp);
                    }
                }
            }
            false
        } else {
            true
        };
        let chat_id = sess.chat_id;
        if mark_now {
            s.mark_pending_webapp_submission_accepted();
        }
        s.state_dirty = true;
        (chat_id, code)
    };

    save_state_snapshot(state, ports, config).await?;

    // The assistant already asked where to deliver the schedule before confirmation.
    if try_complete_private_setup(state, ports, config, user_id).await? {
        return Ok(());
    }

    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != SetupStep::AwaitChannel {
        return Ok(());
    }

    let message_text = channel_prompt(&session, config, &channel_link_code);
    let rows = build_await_channel_navigation_rows(&session);
    let rendered =
        send_or_edit_setup_wizard_message(state, ports, config, user_id, &message_text, &rows)
            .await?;
    if !rendered {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.await_channel_message_id = None;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        let _ = send_private_text_safe(state, ports, config, chat_id, &message_text, false).await?;
    }
    Ok(())
}

/// Resumes a setup session initialized from a shared Data API address card (`shared:bind:*`).
pub async fn continue_shared_bind_session(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    needs_line_choice: bool,
) -> BotResult<()> {
    if needs_line_choice {
        send_address_group_confirmation(state, ports, config, user_id).await
    } else {
        move_to_await_channel_step(state, ports, config, user_id).await
    }
}

/// Completes a private destination explicitly selected in the WebApp or assistant.
pub async fn try_complete_private_setup(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> BotResult<bool> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(false);
    };
    let assistant_private = session.assistant_address_target == "private"
        && session.step == SetupStep::AwaitChannel
        && session.user_id == user_id
        && session.chat_id == user_id
        && user_id > 0;
    if !assistant_private && !is_webapp_private_setup(&session) {
        return Ok(false);
    }
    let synthetic = TelegramMessageDto {
        sender_chat: Some(TelegramChatDto {
            id: session.chat_id,
            chat_type: Some("private".to_string()),
            ..TelegramChatDto::default()
        }),
        ..TelegramMessageDto::default()
    };
    let completed =
        finalize_subscription(state, ports, config, user_id, &synthetic, false, true, None).await?;
    if completed && assistant_private {
        if let Some(mid) = session.setup_wizard_message_id.filter(|&id| id > 0) {
            retire_inline_controls(ports, config, user_id, mid).await;
        }
    }
    Ok(completed || read_session(state, user_id).is_none())
}

// ── Data API Personal Address Provisioning ───────────────────────────────────

async fn add_data_api_setup_address(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
) -> BotResult<Option<DtekDataApiSubscription>> {
    let Some(region_id) = session.region_id.as_deref() else {
        return Ok(None);
    };
    if !uses_data_api(ports, config, region_id) {
        return Ok(None);
    }
    if session.group_only_setup
        || session.setup_manual_group_key == ALL_GROUPS_SENTINEL
        || is_setup_street_missing(ports, config, session)
        || session.house.as_deref().is_none_or(|h| h.trim().is_empty())
    {
        return Ok(None);
    }
    let Some(api) = &ports.data_api else {
        return Ok(None);
    };
    let Some(source_id) = source_id_for_region(region_id) else {
        return Ok(None);
    };
    let settlement = data_api_settlement(region_id, session.city.as_deref().unwrap_or(""));
    let street = session.street.as_deref().unwrap_or("").to_string();
    let building = session.house.as_deref().unwrap_or("").to_string();

    if session.binding_shared_address_id > 0 {
        let existing = if session.assistant_address_target.is_empty() {
            api.get_subscription(session.user_id, session.binding_shared_address_id)
                .await?
        } else {
            api.get_subscription_fresh(session.user_id, session.binding_shared_address_id)
                .await?
        };
        if existing.id != session.binding_shared_address_id
            || existing.source_id != source_id
            || existing.settlement != settlement
            || existing.street != street
            || existing.building != building
        {
            return Err(BotLogicError::DataApi {
                classification: "address_mismatch".to_string(),
                status_code: None,
                retry_after_secs: None,
                message: "address_mismatch".to_string(),
            });
        }
        return Ok(Some(existing));
    }

    match api.get_user(session.user_id).await {
        Ok(_) => {}
        Err(BotLogicError::DataApi {
            status_code: Some(404),
            ..
        }) => {
            let _ = api.ensure_user(session.user_id, None).await?;
        }
        Err(err) => return Err(err),
    }

    let created = api
        .create_subscription(
            session.user_id,
            &DtekDataApiSubscriptionCreate {
                source_id: source_id.to_string(),
                settlement: settlement.to_string(),
                street: street.clone(),
                building,
                label: String::new(),
                enabled: true,
            },
        )
        .await?;
    {
        let mut s = state.borrow_mut();
        s.data_api_live_subscriptions.clear();
        s.bump_data_api_user_revision(session.user_id);
    }

    let Some(subscription) = created.subscription.filter(|_| !created.pending) else {
        if let Err(err) = api
            .create_street_watch(source_id, settlement, &street)
            .await
        {
            if err.is_cancelled() {
                return Err(err);
            }
        }
        return Err(BotLogicError::InvalidInput(
            DATA_API_PENDING_SAVE_BUILDINGS_MSG.to_string(),
        ));
    };
    Ok(Some(subscription))
}

async fn show_address_edit_retry(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    error: &str,
) -> BotResult<()> {
    let session = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        sess.step = SetupStep::AwaitAddressConfirmation;
        sess.updated_at_utc = Utc::now();
        let cloned = sess.clone();
        s.state_dirty = true;
        cloned
    };
    let region_name = session
        .region_id
        .as_deref()
        .map(|r| config.region_display_name(r))
        .unwrap_or_default();
    let address = build_address_label_exact(
        &region_name,
        session.city.as_deref().unwrap_or(""),
        session.street.as_deref().unwrap_or(""),
        session.house.as_deref().unwrap_or(""),
    );
    let mut rows = vec![vec![InlineButton::callback(
        "🔄 Повторити збереження",
        "setup:confirm:retry_edit",
    )]];
    rows.extend(build_setup_navigation_rows(&session));
    let text = format!(
        "{}\n\nВибрана адреса: {}\nВибір збережено в налаштуванні. Натисніть «Повторити збереження» або поверніться назад.",
        sanitize_for_telegram_html(error),
        sanitize_for_telegram_html(&address)
    );
    let _ = send_or_edit_setup_wizard_message(state, ports, config, user_id, &text, &rows).await?;
    Ok(())
}

// ── Apply Edited Address (`HostedService.cs:5164-5278`) ──────────────────────

pub async fn apply_edited_address(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    edit_message_id: Option<i32>,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let region_id = session.region_id.as_deref().unwrap_or("").trim();
    let house = session.house.as_deref().unwrap_or("").trim();
    let sub_key = session.editing_subscription_id.trim();

    if region_id.is_empty()
        || is_setup_street_missing(ports, config, &session)
        || house.is_empty()
        || sub_key.is_empty()
    {
        {
            let mut s = state.borrow_mut();
            s.persistent.setup_sessions.remove(&user_id.to_string());
            s.state_dirty = true;
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія редагування пошкоджена. Надішліть /edit ще раз.",
            false,
        )
        .await?;
        return Ok(());
    }

    let existing = {
        let s = state.borrow();
        s.persistent
            .subscriptions
            .get(sub_key)
            .filter(|sub| {
                sub.owner_user_id == user_id
                    && (session.editing_channel_chat_id.is_empty()
                        || session.editing_channel_chat_id == sub.channel_chat_id)
            })
            .cloned()
    };
    let Some(mut subscription) = existing else {
        {
            let mut s = state.borrow_mut();
            s.persistent.setup_sessions.remove(&user_id.to_string());
            s.state_dirty = true;
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Не знайдено ваш чат для редагування. Надішліть /edit ще раз.",
            false,
        )
        .await?;
        return Ok(());
    };

    let region_name = config.region_display_name(region_id);
    let new_city = session.city.clone().unwrap_or_default();
    let new_street = session.street.clone().unwrap_or_default();
    let address_changed = !subscription.region_id.eq_ignore_ascii_case(region_id)
        || data_api_settlement(&subscription.region_id, &subscription.city)
            != data_api_settlement(region_id, &new_city)
        || subscription.street != new_street
        || subscription.house != house
        || subscription.is_all_groups_subscription;

    if address_changed {
        subscription.day_messages = BTreeMap::new();
    }
    if subscription.channel_chat_id.trim().starts_with('-')
        && (subscription.house.trim().is_empty() || subscription.is_all_groups_subscription)
        && !house.trim().is_empty()
    {
        subscription
            .post_appearance_settings
            .get_or_insert_with(Default::default)
            .show_address_line = false;
    }
    leave_all_groups_mode(config, &mut subscription, None);
    subscription.region_id = region_id.to_string();
    subscription.city = new_city;
    subscription.street = new_street;
    subscription.house = house.to_string();
    let selected_line_changed = subscription.selected_line_id != session.setup_line_id;
    subscription.selected_line_id = session.setup_line_id.clone();
    // Editing, unlike adding, must never move one connection on top of another.
    // Resolve this before registering an address or replacing any saved settings.
    let duplicate = state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .find(|other| super::helpers::same_house_line(other, &subscription))
        .cloned();
    if let Some(existing) = duplicate {
        {
            let mut s = state.borrow_mut();
            s.persistent.setup_sessions.remove(&user_id.to_string());
            s.mark_pending_webapp_submission_accepted();
            s.state_dirty = true;
        }
        save_state_snapshot(state, ports, config).await?;
        return render_manage_chat_actions(
            state,
            ports,
            config,
            session.chat_id,
            &existing,
            edit_message_id,
            Some("Цей графік уже є в цьому чаті. Попередню адресу залишено без змін."),
            session.manage_return_list_page,
        )
        .await;
    }
    let shared_address = match add_data_api_setup_address(state, ports, config, &session).await {
        Ok(addr) => addr,
        Err(err) if err.is_cancelled() => return Err(err),
        Err(err) => {
            show_address_edit_retry(state, ports, config, user_id, data_api_failure_text(&err))
                .await?;
            return Ok(());
        }
    };
    if address_changed || selected_line_changed || subscription.line_selection_needs_confirmation {
        subscription.last_confirmed_group_key = None;
        subscription.last_confirmed_line_count = 0;
    }
    subscription.line_selection_needs_confirmation = false;
    subscription.address_label = build_address_label_exact(
        &region_name,
        &subscription.city,
        &subscription.street,
        &subscription.house,
    );
    subscription.last_outage_info_text = None;
    subscription.last_outage_info_change_key = None;
    remember_owner_notified_sync_error(&mut subscription);
    if !super::schedule_view::access_issue(&subscription) {
        subscription.last_sync_error = None;
    }

    let manual = session.setup_manual_group_key.trim();
    let suggested = session.setup_suggested_group_key.trim();
    subscription.manual_group_key = (!manual.is_empty()).then(|| manual.to_string());
    if subscription.manual_group_key.is_none() {
        subscription.group_key = (!suggested.is_empty()).then(|| suggested.to_string());
        subscription.group_label = (!suggested.is_empty())
            .then(|| build_group_label_with_line(suggested, Some(&session.setup_line_label)));
    } else {
        subscription.group_key = Some(manual.to_string());
        subscription.group_label = Some(build_manual_group_label(manual));
    }
    subscription.updated_at_utc = Utc::now();

    let bot_id = ensure_bot_user_id(state, ports, config).await.unwrap_or(0);
    let binding = shared_address.as_ref().and_then(|addr| {
        (addr.id > 0 && data_api_address_matches(&subscription, addr)).then(|| BotDataApiBinding {
            bot_id,
            legacy_subscription_id: subscription.subscription_id.clone(),
            telegram_user_id: subscription.owner_user_id,
            user_subscription_id: addr.id,
            address_id: addr.address_id.clone(),
            source_id: addr.source_id.clone(),
            settlement: addr.settlement.clone(),
            street: addr.street.clone(),
            building: addr.building.clone(),
            last_synchronized_at_utc: Utc::now(),
            mapping_generation: String::new(),
        })
    });

    subscription.setup_attempt = session.setup_attempt.clone().map(|mut attempt| {
        attempt.via(&session);
        attempt.edited = true;
        attempt
    });
    if save_publication_state_atomic(
        state,
        ports,
        config,
        subscription.clone(),
        binding.as_ref(),
        user_id,
        true,
    )
    .await
    .is_err()
    {
        show_address_edit_retry(
            state,
            ports,
            config,
            user_id,
            "Не вдалося зберегти зміну. Поточна адреса та графіки не змінені.",
        )
        .await?;
        return Ok(());
    }

    let queued = queue_interactive_sync(
        state,
        ports,
        config,
        session.chat_id,
        user_id,
        Some(sub_key),
        false,
        "edit",
    )
    .await;
    render_manage_chat_actions(
        state,
        ports,
        config,
        session.chat_id,
        &subscription,
        edit_message_id,
        Some(&format!("Адресу оновлено. {queued}")),
        session.manage_return_list_page,
    )
    .await
}

// ── Finalize Subscription (`HostedService.cs:5280-5696`) ─────────────────────

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
pub async fn finalize_subscription(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    message: &TelegramMessageDto,
    allow_group_like_forward: bool,
    allow_private_chat: bool,
    resolved_message_thread_name: Option<String>,
) -> BotResult<bool> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(false);
    };

    // The target may be a channel or a forum topic. Setup controls and full
    // addresses belong exclusively to the owner's private conversation.
    if user_id <= 0
        || session.user_id != user_id
        || session.chat_id != user_id
        || !matches!(
            session.assistant_address_target.as_str(),
            "" | "private" | "channel"
        )
    {
        return Ok(false);
    }

    if is_oe_region(session.region_id.as_deref())
        && (!data_api_enabled(ports, config)
            || session
                .city
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || session
                .street
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || session
                .house
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()))
    {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Для цього регіону оберіть графік за групою через підключений сервіс даних. Пошук адрес недоступний.",
            false,
        )
        .await?;
        return Ok(false);
    }

    if group_only_setup_has_address(&session) {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Це налаштування лише за групою. Для додавання адреси відкрийте /setup.",
            true,
        )
        .await?;
        return Ok(false);
    }

    let has_street = !is_setup_street_missing(ports, config, &session);
    let has_house = session
        .house
        .as_deref()
        .is_some_and(|h| !h.trim().is_empty());
    let has_address = has_street && has_house;
    let has_partial_address = has_street != has_house;
    let is_all_groups = session.setup_manual_group_key == ALL_GROUPS_SENTINEL;
    let has_manual_group_only =
        !session.setup_manual_group_key.trim().is_empty() && !has_street && !has_house;

    let Some(region_id) = session
        .region_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        {
            let mut s = state.borrow_mut();
            s.persistent.setup_sessions.remove(&user_id.to_string());
            s.state_dirty = true;
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(false);
    };

    if has_partial_address {
        if has_street {
            if let Some((rid, source_url, include_city)) =
                get_setup_region_context(&session, config)
            {
                let street = session.street.clone().unwrap_or_default();
                proceed_to_house_step(
                    state,
                    ports,
                    config,
                    user_id,
                    &street,
                    &rid,
                    &source_url,
                    include_city,
                )
                .await?;
                return Ok(false);
            }
        } else {
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitStreet;
                    sess.house = None;
                    sess.house_candidates.clear();
                    sess.house_catalog.clear();
                    sess.house_catalog_key.clear();
                    sess.house_filter_query.clear();
                    sess.house_page_index = 0;
                    sess.house_keyboard_message_id = None;
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            handle_street_step(state, ports, config, user_id, "").await?;
            return Ok(false);
        }
    }

    if !has_address && !has_manual_group_only && !is_all_groups {
        {
            let mut s = state.borrow_mut();
            s.persistent.setup_sessions.remove(&user_id.to_string());
            s.state_dirty = true;
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Сесія налаштування пошкоджена. Надішліть /setup і повторіть налаштування.",
            false,
        )
        .await?;
        return Ok(false);
    }

    let destination = setup_destination(&session);
    if destination == "private" && !allow_private_chat {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            user_id,
            "Щоб отримувати графік тут, повторіть спробу кнопкою нижче.",
            false,
        )
        .await?;
        return Ok(false);
    }

    let Some(channel_input) =
        try_resolve_channel_input(message, allow_group_like_forward, allow_private_chat)
    else {
        if destination == "channel" {
            let prompt = channel_prompt(&session, config, &session.channel_link_code);
            let _ = send_private_text_safe(state, ports, config, user_id, &prompt, false).await?;
            return Ok(false);
        }
        let expected_code = if session.channel_link_code.trim().is_empty() {
            "XXXXXX"
        } else {
            session.channel_link_code.trim()
        };
        if expected_code != "XXXXXX"
            && try_extract_channel_link_code(message.text.as_deref())
                .is_some_and(|c| c.eq_ignore_ascii_case(expected_code))
        {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                &format!(
                    "Надішліть <code>/link {expected_code}</code> у потрібний канал, групу чи тему. Для себе натисніть «{RECEIVE_HERE_BUTTON}»."
                ),
                false,
            )
            .await?;
            return Ok(false);
        }
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Надішліть <code>/link {expected_code}</code> у чат чи тему або перешліть сюди допис із каналу. Для себе натисніть «{RECEIVE_HERE_BUTTON}»."
            ),
            false,
        )
        .await?;
        return Ok(false);
    };

    let validation =
        validate_channel_access(state, ports, config, &channel_input, allow_private_chat).await?;
    let Some(channel_chat_id) = validation
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Не вдалося підключити чат: {}",
                sanitize_for_telegram_html(
                    validation
                        .error_text
                        .as_deref()
                        .unwrap_or("невідома помилка")
                )
            ),
            false,
        )
        .await?;
        return Ok(false);
    };
    if !validation.success {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            &format!(
                "Не вдалося підключити чат: {}",
                sanitize_for_telegram_html(
                    validation
                        .error_text
                        .as_deref()
                        .unwrap_or("невідома помилка")
                )
            ),
            false,
        )
        .await?;
        return Ok(false);
    }

    if is_community_forum_chat(ports, config, &channel_chat_id).await? {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Група спільноти бота призначена лише для обговорень та оновлень — підключати сюди публікацію графіків заборонено.",
            false,
        )
        .await?;
        return Ok(false);
    }

    // Channels and groups alike: only an admin may bind a chat; private chat must match session owner.
    let chat_kind = validation
        .chat_type
        .as_deref()
        .map(|t| t.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if chat_kind == "private" {
        if !allow_private_chat
            || destination == "channel"
            || channel_chat_id.trim() != session.user_id.to_string()
        {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                "Особисті сповіщення доступні лише у вашому чаті з ботом.",
                false,
            )
            .await?;
            return Ok(false);
        }
    } else if session.assistant_address_target.is_empty() {
        // Assistant destinations check both the chosen type and admin rights below.
        let owner_member = ports
            .telegram
            .get_chat_member(&config.bot.bot_token, &channel_chat_id, session.user_id)
            .await?;
        let is_owner_admin = owner_member.success
            && owner_member
                .status
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .is_some_and(|st| matches!(st.as_str(), "administrator" | "creator"));
        if !is_owner_admin {
            let msg = if chat_kind == "channel" {
                "Підключити канал може лише його адміністратор. Перевірте свої права й повторіть підключення."
            } else {
                "Підключити групу може лише її адміністратор. Перевірте свої права й повторіть підключення."
            };
            let _ =
                send_private_text_safe(state, ports, config, session.chat_id, msg, false).await?;
            return Ok(false);
        }
    }
    if !session.assistant_address_target.is_empty()
        && !crate::assistant::validate_assistant_address_target(
            ports,
            config,
            &session,
            &channel_chat_id,
            Some(&chat_kind),
        )
        .await?
    {
        return Ok(false);
    }

    let detected_thread_id = resolve_message_thread_id(message);
    let detected_thread_name = resolved_message_thread_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| resolve_message_thread_name(message));

    let owned_by_other = {
        let s = state.borrow();
        s.persistent.subscriptions.values().any(|x| {
            x.channel_chat_id.eq_ignore_ascii_case(&channel_chat_id)
                && x.owner_user_id != session.user_id
        })
    };
    if owned_by_other {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Цей чат вже налаштований іншим користувачем цього бота.",
            false,
        )
        .await?;
        return Ok(false);
    }

    let region_name = config.region_display_name(&region_id);
    let mut selected_manual_group = (!session.setup_manual_group_key.trim().is_empty())
        .then(|| session.setup_manual_group_key.trim().to_string());
    let selected_suggested_group = (!session.setup_suggested_group_key.trim().is_empty())
        .then(|| session.setup_suggested_group_key.trim().to_string());
    let selected_city = session.city.clone().unwrap_or_default();
    let selected_street = session.street.clone().unwrap_or_default();
    let selected_house = session.house.clone().unwrap_or_default();

    let address_label = if is_all_groups {
        selected_manual_group = None;
        if region_name.trim().is_empty() {
            "Всі групи".to_string()
        } else {
            format!("{region_name}, всі групи")
        }
    } else if selected_manual_group.is_some()
        && is_setup_street_missing(ports, config, &session)
        && selected_house.trim().is_empty()
    {
        build_group_only_address_label(
            Some(&region_name),
            selected_manual_group.as_deref().unwrap_or(""),
        )
    } else {
        build_address_label_exact(
            &region_name,
            &selected_city,
            &selected_street,
            &selected_house,
        )
    };

    // A verified multi-line house can have several lines on the same group.
    // Keep the legacy fallback for a renamed single line only.
    let bound_address = if assistant_auto_group(&session) && session.binding_shared_address_id > 0 {
        match add_data_api_setup_address(state, ports, config, &session).await {
            Ok(row) => row,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                let _ = send_private_text_safe(
                    state,
                    ports,
                    config,
                    user_id,
                    data_api_failure_text(&err),
                    false,
                )
                .await?;
                return Ok(false);
            }
        }
    } else {
        None
    };
    let checked_bound_address = bound_address.is_some();
    let mut exact_line = false;
    if let Some(row) = &bound_address {
        let lines = confirmed_setup_address_lines(row);
        exact_line = lines.len() > 1;
        if reconfirm_changed_group(state, ports, config, &session, lines, Some(row.id)).await? {
            return Ok(false);
        }
    }
    let (mut existing, mut new_sub_id) = {
        let s = state.borrow();
        let found = find_existing_publication(
            s.persistent
                .subscriptions
                .values()
                .filter(|sub| !exact_line || sub.selected_line_id == session.setup_line_id),
            session.user_id,
            &channel_chat_id,
            detected_thread_id,
            &region_id,
            &selected_city,
            &selected_street,
            &selected_house,
            selected_manual_group.as_deref(),
            is_all_groups,
            Some(&session.setup_line_id),
            selected_suggested_group.as_deref(),
        )
        .cloned();
        let sub_id = found
            .as_ref()
            .map(|e| e.subscription_id.clone())
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| s.create_subscription_id());
        (found, sub_id)
    };

    if !session.editing_subscription_id.is_empty() {
        // Address edits finish separately. Only an explicitly paused connection may move.
        let previous = state
            .borrow()
            .persistent
            .subscriptions
            .get(&session.editing_subscription_id)
            .filter(|sub| {
                sub.owner_user_id == user_id
                    && !sub.enabled
                    && super::schedule_view::access_issue(sub)
                    && sub.channel_chat_id == session.editing_channel_chat_id
                    && sub.region_id == region_id
                    && sub.city == selected_city
                    && sub.street == selected_street
                    && sub.house == selected_house
                    && sub.selected_line_id == session.setup_line_id
                    && sub.is_all_groups_subscription == is_all_groups
                    && sub.manual_group_key == selected_manual_group
                    && (sub.channel_chat_id != channel_chat_id
                        || sub.message_thread_id != detected_thread_id)
            })
            .cloned();
        if previous.is_none() || existing.is_some() {
            let _ = send_private_text_safe(state, ports, config, session.chat_id,
                "Попереднє підключення змінилося або цей графік уже є в обраному чаті. Оберіть інший чат чи поверніться до списку підключень.",
                false).await?;
            return Ok(false);
        }
        existing = previous;
        new_sub_id.clone_from(&session.editing_subscription_id);
    }

    if !session.assistant_address_target.is_empty() {
        if let Some(sub) = existing.as_ref() {
            let notice = if sub.enabled {
                "Цей графік уже підключено. Налаштування збережено без змін."
            } else {
                "Цей графік уже додано. Сповіщення залишаються на паузі."
            };
            {
                let mut s = state.borrow_mut();
                s.persistent.setup_sessions.remove(&user_id.to_string());
                s.state_dirty = true;
                s.set_assistant_mode_enabled(user_id, false);
            }
            save_state_snapshot(state, ports, config).await?;
            render_manage_chat_actions(
                state,
                ports,
                config,
                user_id,
                sub,
                None,
                Some(notice),
                session.manage_return_list_page,
            )
            .await?;
            if !allow_private_chat {
                if let Some(mid) = session.await_channel_message_id.filter(|&id| id > 0) {
                    retire_inline_controls(ports, config, user_id, mid).await;
                }
            }
            return Ok(true);
        }
        if session.group_only_setup || !session.setup_manual_group_key.trim().is_empty() {
            let active = crate::assistant::proposals::assistant_group_is_active(
                ports,
                config,
                &region_id,
                &session.setup_manual_group_key,
            )
            .await;
            if active != Some(true) {
                let notice = if active.is_some() {
                    "Цієї групи більше немає в регіоні. Поверніться до вибору групи."
                } else {
                    "Не вдалося перевірити групу. Повторіть спробу пізніше."
                };
                let _ =
                    send_private_text_safe(state, ports, config, user_id, notice, false).await?;
                return Ok(false);
            }
        }
    }

    let shared_address = if checked_bound_address {
        bound_address
    } else {
        match add_data_api_setup_address(state, ports, config, &session).await {
            Ok(addr) => addr,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                let _ = send_private_text_safe(
                    state,
                    ports,
                    config,
                    session.chat_id,
                    data_api_failure_text(&err),
                    false,
                )
                .await?;
                return Ok(false);
            }
        }
    };

    // A shared address can change after the confirmation card, including while
    // the user is connecting a channel. Check the actual row before binding it.
    if assistant_auto_group(&session) && !checked_bound_address {
        let (lines, row_id) = if let Some(row) = &shared_address {
            (confirmed_setup_address_lines(row), Some(row.id))
        } else {
            (
                try_resolve_setup_address_lines(ports, config, &session).await,
                None,
            )
        };
        if reconfirm_changed_group(state, ports, config, &session, lines, row_id).await? {
            return Ok(false);
        }
    }

    let is_new_subscription = existing.is_none();
    let existing_thread_id = existing
        .as_ref()
        .and_then(|e| e.message_thread_id.filter(|&v| v > 0));
    let message_thread_name = detected_thread_id.and_then(|tid| {
        detected_thread_name.clone().or_else(|| {
            if existing_thread_id == Some(tid)
                && existing
                    .as_ref()
                    .is_some_and(|s| s.channel_chat_id == channel_chat_id)
            {
                existing
                    .as_ref()
                    .and_then(|e| e.message_thread_name.clone())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            }
        })
    });

    let publish_target_changed = existing.as_ref().is_some_and(|e| {
        !e.channel_chat_id.eq_ignore_ascii_case(&channel_chat_id)
            || existing_thread_id != detected_thread_id
    });
    let day_messages = if publish_target_changed {
        BTreeMap::new()
    } else {
        existing
            .as_ref()
            .map(|e| e.day_messages.clone())
            .unwrap_or_default()
    };

    let selected_line_id = if let Some(ref ex) = existing {
        if publication_line_identity(Some(&session.setup_line_id)).is_empty()
            && !publication_line_identity(Some(&ex.selected_line_id)).is_empty()
        {
            ex.selected_line_id.clone()
        } else {
            session.setup_line_id.clone()
        }
    } else {
        session.setup_line_id.clone()
    };

    let same_confirmed_house = existing.as_ref().is_some_and(|ex| {
        ex.region_id == region_id
            && ex.city == selected_city
            && ex.street == selected_street
            && ex.house == selected_house
            && ex.selected_line_id == selected_line_id
            && !ex.line_selection_needs_confirmation
    });

    let now = Utc::now();
    let mut subscription = ChannelSubscriptionState {
        subscription_id: new_sub_id.clone(),
        channel_chat_id: channel_chat_id.clone(),
        message_thread_id: detected_thread_id,
        message_thread_name,
        channel_display_name: build_channel_display_name(&validation),
        owner_user_id: session.user_id,
        region_id: region_id.clone(),
        city: selected_city,
        street: selected_street,
        house: selected_house,
        selected_line_id,
        last_confirmed_group_key: if same_confirmed_house {
            existing
                .as_ref()
                .and_then(|e| e.last_confirmed_group_key.clone())
        } else {
            None
        },
        last_confirmed_line_count: if same_confirmed_house {
            existing
                .as_ref()
                .map(|e| e.last_confirmed_line_count)
                .unwrap_or(0)
        } else {
            0
        },
        address_label,
        is_all_groups_subscription: is_all_groups,
        manual_group_key: if is_all_groups {
            None
        } else if selected_manual_group.is_some() {
            selected_manual_group.clone()
        } else if selected_suggested_group.is_some() {
            None
        } else {
            existing.as_ref().and_then(|e| e.manual_group_key.clone())
        },
        last_outage_info_text: existing
            .as_ref()
            .and_then(|e| e.last_outage_info_text.clone()),
        last_outage_info_change_key: existing
            .as_ref()
            .and_then(|e| e.last_outage_info_change_key.clone()),
        notify_on_schedule_changes: existing
            .as_ref()
            .map(|e| e.notify_on_schedule_changes)
            .unwrap_or(true),
        notify_on_outage_info_changes: existing
            .as_ref()
            .map(|e| e.notify_on_outage_info_changes)
            .unwrap_or(false),
        dtek_outage_emergency_only: existing
            .as_ref()
            .map(|e| e.dtek_outage_emergency_only)
            .unwrap_or(false),
        notify_on_restoration_time_changes: existing
            .as_ref()
            .map(|e| e.notify_on_restoration_time_changes)
            .unwrap_or(true),
        reminder_minutes: existing.as_ref().map(|e| e.reminder_minutes).unwrap_or(0),
        reminder_configured_at_utc: existing.as_ref().and_then(|e| e.reminder_configured_at_utc),
        delete_old_message_on_schedule_update: existing
            .as_ref()
            .map(|e| e.delete_old_message_on_schedule_update)
            .unwrap_or(false),
        post_appearance_settings: existing
            .as_ref()
            .and_then(|e| e.post_appearance_settings.clone()),
        enabled: existing.as_ref().map(|e| e.enabled).unwrap_or(true),
        created_at_utc: existing.as_ref().map(|e| e.created_at_utc).unwrap_or(now),
        assistant_funnel_id: existing
            .as_ref()
            .and_then(|e| e.assistant_funnel_id.clone())
            .or_else(|| session.assistant_funnel_id.clone()),
        assistant_first_delivery_at_utc: existing
            .as_ref()
            .and_then(|e| e.assistant_first_delivery_at_utc),
        updated_at_utc: now,
        day_messages,
        change_history: existing
            .as_ref()
            .map(|e| e.change_history.clone())
            .unwrap_or_default(),
        ..ChannelSubscriptionState::default()
    };

    if publish_target_changed {
        subscription.enabled = true;
        let old = subscription
            .post_appearance_settings
            .take()
            .unwrap_or_default();
        subscription.post_appearance_settings = Some(dtek_core::models::PostAppearanceSettings {
            show_address_line: subscription.house.trim().is_empty(),
            emergency_sound_enabled: old.emergency_sound_enabled,
            emergency_delete_minutes: old.emergency_delete_minutes,
            quiet_hours_enabled: old.quiet_hours_enabled,
            quiet_hours_start: old.quiet_hours_start,
            quiet_hours_end: old.quiet_hours_end,
            quiet_hours_ranges: old.quiet_hours_ranges,
            ..Default::default()
        });
        subscription.last_outage_info_text = None;
        subscription.last_outage_info_change_key = None;
    }
    if let Some(paused) = existing.as_ref().filter(|sub| {
        !publish_target_changed && !sub.enabled && super::schedule_view::access_issue(sub)
    }) {
        subscription
            .last_sync_error
            .clone_from(&paused.last_sync_error);
        subscription
            .last_owner_notified_sync_error
            .clone_from(&paused.last_owner_notified_sync_error);
    }
    if existing.is_none() {
        // A new group or channel must opt in before its first post can identify a house.
        // This also covers the in-chat wizard and older WebApp clients.
        if subscription.channel_chat_id.trim().starts_with('-')
            && !subscription.house.trim().is_empty()
        {
            subscription
                .post_appearance_settings
                .get_or_insert_with(Default::default)
                .show_address_line = false;
        }
        subscription.notify_on_outage_info_changes =
            supports_dtek_house_outage_notifications(&subscription);
        subscription.dtek_outage_emergency_only = subscription.notify_on_outage_info_changes;
    }
    // Re-selecting the same address and chat can resolve to an existing publication.
    // Only a new publication inherits onboarding defaults and explicit first-run choices.
    if is_new_subscription && is_new_webapp_setup(&session) {
        if let Some(ref prefs) = session.web_app_preferences {
            apply_setup_preferences(&mut subscription, prefs);
        }
    }

    if let Some(ref manual) = subscription.manual_group_key {
        let trimmed = manual.trim();
        subscription.group_key = Some(trimmed.to_string());
        subscription.group_label = Some(build_manual_group_label(trimmed));
    } else if let Some(ref suggested) = selected_suggested_group {
        subscription.group_key = Some(suggested.clone());
        subscription.group_label = Some(build_group_label_with_line(
            suggested,
            Some(&session.setup_line_label),
        ));
    }

    let bot_id = ensure_bot_user_id(state, ports, config).await.unwrap_or(0);
    let binding = shared_address.as_ref().and_then(|addr| {
        (addr.id > 0 && data_api_address_matches(&subscription, addr)).then(|| BotDataApiBinding {
            bot_id,
            legacy_subscription_id: subscription.subscription_id.clone(),
            telegram_user_id: subscription.owner_user_id,
            user_subscription_id: addr.id,
            address_id: addr.address_id.clone(),
            source_id: addr.source_id.clone(),
            settlement: addr.settlement.clone(),
            street: addr.street.clone(),
            building: addr.building.clone(),
            last_synchronized_at_utc: now,
            mapping_generation: String::new(),
        })
    });

    let mark_receipt = is_pending_private_webapp_submission(&state.borrow(), &session);
    subscription.setup_attempt = session.setup_attempt.clone().map(|mut attempt| {
        attempt.via(&session);
        attempt.edited = existing.is_some();
        attempt
    });
    if save_publication_state_atomic(
        state,
        ports,
        config,
        subscription.clone(),
        binding.as_ref(),
        user_id,
        mark_receipt,
    )
    .await
    .is_err()
    {
        send_interactive_sync_notice(
            state,
            ports,
            config,
            session.chat_id,
            "Не вдалося зберегти підключення. Поточна адреса та графіки не змінені; код і кнопки залишаються чинними. Спробуйте ще раз.",
        )
        .await?;
        return Ok(false);
    }

    if let Some(ref funnel_id) = session.assistant_funnel_id {
        ports.assistant.log_funnel_event(
            crate::ports::FunnelStage::SetupSaved,
            subscription.owner_user_id,
            session.chat_id,
            funnel_id,
            Some(if session.group_only_setup {
                "group"
            } else {
                "address"
            }),
            Some(&subscription.subscription_id),
            true,
        );
    }

    let mut completion_text = if publish_target_changed {
        "✅ Чат змінено."
    } else if is_new_subscription {
        "✅ Графік підключено."
    } else {
        "Цей графік уже підключено. Попередні налаштування збережено."
    }
    .to_string();
    if shared_address.as_ref().is_some_and(|addr| !addr.enabled) {
        completion_text.push_str(
            "\nАдреса на паузі для всіх чатів. Увімкніть її в «☰ Ще» → «📍 Збережені адреси».",
        );
    } else if shared_address
        .as_ref()
        .is_some_and(|addr| !addr.monitoring_active)
    {
        completion_text.push_str(
            "\nАдміністратор призупинив збір даних. Графіки надходитимуть після його відновлення.",
        );
    } else if subscription.enabled {
        let queued = queue_interactive_sync(
            state,
            ports,
            config,
            user_id,
            user_id,
            Some(&new_sub_id),
            is_new_subscription,
            "initial",
        )
        .await;
        completion_text.push('\n');
        completion_text.push_str(&queued);
    }

    {
        let mut s = state.borrow_mut();
        s.set_assistant_mode_enabled(user_id, false);
        s.expanded_manage_settings.remove(&user_id);
    }
    // Send a fresh card. The wizard or WebApp prompt is retired separately.
    render_manage_chat_actions(
        state,
        ports,
        config,
        user_id,
        &subscription,
        None,
        Some(&completion_text),
        session.manage_return_list_page,
    )
    .await?;
    if let Some(mid) = session
        .await_channel_message_id
        .filter(|&id| !allow_private_chat && id > 0)
    {
        retire_inline_controls(ports, config, user_id, mid).await;
    }
    Ok(true)
}

// ── Public Entry Points: Setup Message, Channel Link Code & Setup Callback ───

/// Routes a private chat text/forward message into an active `SetupSessionState`
/// (`UpdateCommandRouting.cs:167-222`, `HostedService.cs:2690-2843`).
pub async fn handle_setup_message(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    message: &TelegramMessageDto,
) -> BotResult<bool> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(false);
    };

    {
        state
            .borrow_mut()
            .set_assistant_mode_enabled(user_id, false);
    }

    let text = message.text.as_deref().unwrap_or("").trim();
    if !text.is_empty() && text.starts_with('/') && session.step != SetupStep::AwaitChannel {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Невідома команда. Продовжуйте налаштування повідомленням або надішліть /cancel, щоб вийти.",
            false,
        )
        .await?;
        return Ok(true);
    }

    handle_setup_step_internal(state, ports, config, user_id, message).await?;
    try_delete_message_silently(ports, config, session.chat_id, message.message_id).await;
    Ok(true)
}

async fn handle_setup_step_internal(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    message: &TelegramMessageDto,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let input = message.text.as_deref().unwrap_or("").trim();

    if session.group_only_setup {
        return handle_group_only_setup_step(state, ports, config, user_id, message).await;
    }

    match session.step {
        SetupStep::AwaitRegion => {
            let Some(region_id) = try_resolve_region(ports, config, input) else {
                let region_choices = ordered_regions(ports, config);
                let labels: Vec<String> = region_choices.iter().map(|(_, d)| d.clone()).collect();
                let nav = build_setup_navigation_rows(&session);
                return send_candidate_choices(
                    state,
                    ports,
                    config,
                    user_id,
                    session.chat_id,
                    "Не вдалося визначити регіон. Оберіть його зі списку.",
                    &labels,
                    |idx| {
                        let rid = region_choices.get(idx).map(|r| r.0.as_str()).unwrap_or("");
                        format!("setup:region:{rid}")
                    },
                    &nav,
                    false,
                    Some(""),
                )
                .await;
            };

            if is_oe_region(Some(&region_id)) && !session.editing_subscription_id.trim().is_empty()
            {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.region_id = None;
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                return render_region_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    Some("Для редагування адреси оберіть регіон із пошуком будинку. Регіональний графік можна додати окремо за групою."),
                )
                .await;
            }

            let req_city = requires_city(config, &region_id);
            let is_editing = !session.editing_subscription_id.trim().is_empty();
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.region_id = Some(region_id.clone());
                    sess.city = if !is_editing || req_city {
                        None
                    } else {
                        Some(String::new())
                    };
                    sess.street = None;
                    sess.house = None;
                    sess.setup_manual_group_key.clear();
                    sess.setup_suggested_group_key.clear();
                    sess.group_candidates.clear();
                    clear_address_candidates(sess);
                    sess.step = if !is_editing {
                        SetupStep::AwaitRegionMode
                    } else if req_city {
                        SetupStep::AwaitCity
                    } else {
                        SetupStep::AwaitStreet
                    };
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }

            if !is_editing {
                render_setup_mode_selection(state, ports, config, user_id).await
            } else if req_city {
                prompt_city_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    &region_id,
                    "Оберіть населений пункт кнопкою нижче.",
                )
                .await
            } else {
                handle_street_step(state, ports, config, user_id, "").await
            }
        }
        SetupStep::AwaitRegionMode => {
            render_setup_mode_selection(state, ports, config, user_id).await
        }
        SetupStep::AwaitCity => handle_city_step(state, ports, config, user_id, input).await,
        SetupStep::AwaitStreet => handle_street_step(state, ports, config, user_id, input).await,
        SetupStep::AwaitHouse => handle_house_step(state, ports, config, user_id, input).await,
        SetupStep::AwaitGroupOnly | SetupStep::AwaitAddressGroupSelection => {
            show_group_picker(state, ports, config, user_id, input).await
        }
        SetupStep::AwaitChannel => {
            let _ =
                finalize_subscription(state, ports, config, user_id, message, false, false, None)
                    .await?;
            Ok(())
        }
        SetupStep::AwaitAddressConfirmation => {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                "Підтвердіть адресу кнопками у попередньому повідомленні.",
                false,
            )
            .await?;
            Ok(())
        }
        SetupStep::AwaitAddressGroupConfirmation => {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                "Підтвердіть групу кнопками у попередньому повідомленні.",
                false,
            )
            .await?;
            Ok(())
        }
    }
}

async fn handle_group_only_setup_step(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    message: &TelegramMessageDto,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if group_only_setup_has_address(&session) {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Це налаштування лише за групою. Для додавання адреси відкрийте /setup.",
            true,
        )
        .await?;
        return Ok(());
    }

    let input = message.text.as_deref().unwrap_or("").trim();
    match session.step {
        SetupStep::AwaitRegion => {
            let Some(region_id) = try_resolve_region(ports, config, input) else {
                return render_region_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    Some("Не вдалося визначити регіон."),
                )
                .await;
            };
            let is_all = session.setup_manual_group_key == ALL_GROUPS_SENTINEL;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.region_id = Some(region_id);
                    sess.city = Some(String::new());
                    sess.street = Some(String::new());
                    sess.house = Some(String::new());
                    clear_address_candidates(sess);
                    sess.setup_suggested_group_key.clear();
                    if !is_all {
                        sess.setup_manual_group_key.clear();
                        sess.step = SetupStep::AwaitGroupOnly;
                    }
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            if is_all {
                move_to_await_channel_step(state, ports, config, user_id).await
            } else {
                show_group_picker(state, ports, config, user_id, "").await
            }
        }
        SetupStep::AwaitGroupOnly => show_group_picker(state, ports, config, user_id, input).await,
        SetupStep::AwaitChannel => {
            let _ =
                finalize_subscription(state, ports, config, user_id, message, false, false, None)
                    .await?;
            Ok(())
        }
        _ => {
            reset_group_only_setup_region(state, user_id);
            render_region_selection(state, ports, config, user_id, None).await
        }
    }
}

fn reset_group_only_setup_region(state: &Rc<RefCell<BotRuntimeState>>, user_id: i64) {
    let mut s = state.borrow_mut();
    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
        let all_groups = sess.setup_manual_group_key == ALL_GROUPS_SENTINEL;
        sess.step = SetupStep::AwaitRegion;
        sess.region_id = None;
        sess.city = Some(String::new());
        sess.street = Some(String::new());
        sess.house = Some(String::new());
        sess.group_candidates.clear();
        sess.setup_manual_group_key = if all_groups {
            ALL_GROUPS_SENTINEL.to_string()
        } else {
            String::new()
        };
        sess.setup_suggested_group_key.clear();
        clear_address_candidates(sess);
        sess.updated_at_utc = Utc::now();
        s.state_dirty = true;
    }
}

/// Handles a `/link <code>` or bare 6–10 digit code posted inside a channel or group
/// (`HostedService.cs:5698-5796`).
async fn is_community_forum_chat(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: &str,
) -> BotResult<bool> {
    let target = chat_id.trim();
    if target.is_empty() {
        return Ok(false);
    }
    let db_path = config.state_db_path();
    let Some(forum) = ports
        .ops_store
        .load_community_forum_config(&db_path)
        .await?
    else {
        return Ok(false);
    };
    Ok(forum.chat_id.trim().eq_ignore_ascii_case(target))
}

pub async fn handle_channel_link_code(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    message: &TelegramMessageDto,
) -> BotResult<bool> {
    let Some(chat) = &message.chat else {
        return Ok(false);
    };
    let chat_type = chat
        .chat_type
        .as_deref()
        .map(|t| t.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        chat_type.as_str(),
        "channel" | "group" | "supergroup" | "private_group" | "private_supergroup"
    ) {
        return Ok(false);
    }

    let Some(posted_code) = try_extract_channel_link_code(message.text.as_deref()) else {
        return Ok(false);
    };

    if is_community_forum_chat(ports, config, &chat.id.to_string()).await? {
        return Ok(true);
    }

    let matched_session = {
        let s = state.borrow();
        s.persistent
            .setup_sessions
            .values()
            .find(|sess| {
                sess.step == SetupStep::AwaitChannel
                    && sess.user_id > 0
                    && sess.chat_id == sess.user_id
                    && !sess.channel_link_code.trim().is_empty()
                    && sess
                        .channel_link_code
                        .trim()
                        .eq_ignore_ascii_case(&posted_code)
            })
            .cloned()
    };

    let Some(session) = matched_session else {
        return Ok(false);
    };

    // In groups, only the session owner (or an anonymous admin posting as the group) may link.
    if chat_type != "channel"
        && message.from.as_ref().map(|u| u.id) != Some(session.user_id)
        && message.sender_chat.as_ref().map(|c| c.id) != Some(chat.id)
    {
        return Ok(true);
    }

    let resolved_thread_name = resolve_message_thread_name(message);
    let synthetic = TelegramMessageDto {
        message_thread_id: message.message_thread_id,
        forward_from_chat: Some(TelegramChatDto {
            id: chat.id,
            chat_type: Some(chat_type),
            title: chat.title.clone(),
            username: chat.username.clone(),
            is_forum: chat.is_forum,
        }),
        ..TelegramMessageDto::default()
    };

    let saved = finalize_subscription(
        state,
        ports,
        config,
        session.user_id,
        &synthetic,
        true,
        false,
        resolved_thread_name,
    )
    .await?;

    if !saved {
        // Reconfirming an updated address revokes the previous link code.
        if !read_session(state, session.user_id).is_some_and(|live| {
            live.step == SetupStep::AwaitChannel
                && live.channel_link_code == session.channel_link_code
        }) {
            return Ok(true);
        }
        state.borrow_mut().touch_setup_session(session.user_id);
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Чат поки не підключено. Код залишається чинним: після усунення помилки надішліть його в чат ще раз. Можна також скасувати налаштування.",
            false,
        )
        .await?;
    }

    Ok(true)
}

/// Handles `quota:*` and `setup:*` inline callbacks with full view-revision & stale-message guards
/// (`UpdateCommandRouting.cs:369-625`, `SetupQuota.cs:95-186`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
pub async fn handle_setup_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    callback_message_id: i32,
    callback_id: &str,
    raw_data: &str,
) -> BotResult<()> {
    if raw_data == "setup:noop" {
        answer_callback_query_safe(ports, config, callback_id, None).await;
        retire_inline_controls(ports, config, chat_id, callback_message_id).await;
        return Ok(());
    }

    // Handle `quota:group` / `quota:allgroups` or group-only setup sessions.
    let new_group_flow = matches!(raw_data, "quota:group" | "quota:allgroups");
    let current_session = read_session(state, user_id);
    if new_group_flow {
        if chat_id != user_id || user_id <= 0 || !data_api_enabled(ports, config) {
            answer_callback_query_safe(
                ports,
                config,
                callback_id,
                Some("Кнопка застаріла. Відкрийте /setup у приватному чаті."),
            )
            .await;
            return Ok(());
        }
        if let Some(ref existing) = current_session {
            let _ = try_reject_stale_setup_callback(
                ports,
                config,
                existing,
                callback_message_id,
                callback_id,
                "quota",
            )
            .await;
            return Ok(());
        }
        let all_groups = raw_data == "quota:allgroups";
        let session = SetupSessionState {
            user_id,
            chat_id,
            step: SetupStep::AwaitRegion,
            group_only_setup: true,
            use_chat_fallback_mode: true,
            setup_manual_group_key: if all_groups {
                ALL_GROUPS_SENTINEL.to_string()
            } else {
                String::new()
            },
            setup_wizard_message_id: (callback_message_id > 0).then_some(callback_message_id),
            house_keyboard_message_id: (callback_message_id > 0).then_some(callback_message_id),
            updated_at_utc: Utc::now(),
            ..SetupSessionState::default()
        };
        write_session(state, session);
        answer_callback_query_safe(ports, config, callback_id, None).await;
        render_region_selection(state, ports, config, user_id, None).await?;
        return Ok(());
    }

    let Some((action, raw_payload)) = try_parse_setup_callback_data(Some(raw_data)) else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невідома кнопка.")).await;
        return Ok(());
    };

    if action == "noop" {
        answer_callback_query_safe(ports, config, callback_id, None).await;
        return Ok(());
    }

    let Some(session) = current_session else {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Сесія застаріла. Надішліть /setup."),
        )
        .await;
        retire_inline_controls(ports, config, chat_id, callback_message_id).await;
        return Ok(());
    };

    if try_reject_stale_setup_callback(
        ports,
        config,
        &session,
        callback_message_id,
        callback_id,
        &action,
    )
    .await
    {
        return Ok(());
    }

    let Some(payload) =
        try_read_current_setup_view_payload(session.setup_view_revision, &raw_payload)
    else {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Список уже оновився. Оберіть варіант в останній картці. Якщо її немає — відкрийте /setup."),
        )
        .await;
        if callback_message_id > 0
            && get_active_setup_callback_message_id(&session)
                .is_some_and(|active| active != callback_message_id)
        {
            retire_inline_controls(ports, config, session.chat_id, callback_message_id).await;
        }
        return Ok(());
    };

    if callback_message_id > 0 && session.setup_wizard_message_id != Some(callback_message_id) {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.setup_wizard_message_id = Some(callback_message_id);
            sess.house_keyboard_message_id = Some(callback_message_id);
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }

    // Group-only restricted path (`SetupQuota.cs:149-185`).
    if session.group_only_setup {
        return handle_group_only_callback(
            state,
            ports,
            config,
            user_id,
            callback_message_id,
            callback_id,
            &action,
            &payload,
        )
        .await;
    }

    match action.as_str() {
        "region" => {
            if session.step != SetupStep::AwaitRegion {
                answer_callback_query_safe(
                    ports,
                    config,
                    callback_id,
                    Some("Список застарів. Оновіть вибір."),
                )
                .await;
                return Ok(());
            }
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let synthetic = TelegramMessageDto {
                text: Some(payload),
                ..TelegramMessageDto::default()
            };
            handle_setup_step_internal(state, ports, config, user_id, &synthetic).await?;
        }
        "city" => {
            handle_indexed_callback_selection(
                state,
                ports,
                config,
                user_id,
                callback_id,
                &payload,
                SetupStep::AwaitCity,
                &session.city_candidates,
            )
            .await?;
        }
        "street" => {
            handle_indexed_callback_selection(
                state,
                ports,
                config,
                user_id,
                callback_id,
                &payload,
                SetupStep::AwaitStreet,
                &session.street_candidates,
            )
            .await?;
        }
        "house" => {
            if session.step != SetupStep::AwaitHouse {
                answer_callback_query_safe(
                    ports,
                    config,
                    callback_id,
                    Some("Список застарів. Оновіть вибір."),
                )
                .await;
                return Ok(());
            }
            let Ok(idx) = payload.parse::<usize>() else {
                answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір."))
                    .await;
                return Ok(());
            };
            let Some(picked) = idx
                .checked_sub(1)
                .and_then(|i| session.house_candidates.get(i))
            else {
                answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір."))
                    .await;
                return Ok(());
            };
            answer_callback_query_safe(ports, config, callback_id, None).await;
            complete_address_setup(state, ports, config, user_id, picked).await?;
        }
        "house_page" => {
            if session.step != SetupStep::AwaitHouse {
                answer_callback_query_safe(
                    ports,
                    config,
                    callback_id,
                    Some("Список застарів. Оновіть вибір."),
                )
                .await;
                return Ok(());
            }
            let Ok(page_idx) = payload.parse::<i32>() else {
                answer_callback_query_safe(ports, config, callback_id, Some("Невірна сторінка."))
                    .await;
                return Ok(());
            };
            if session.house_candidates.is_empty() {
                answer_callback_query_safe(ports, config, callback_id, Some("Список порожній."))
                    .await;
                return Ok(());
            }
            answer_callback_query_safe(ports, config, callback_id, None).await;
            show_house_candidates_page(state, ports, config, user_id, page_idx).await?;
        }
        "confirm" => {
            handle_address_confirmation_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                &payload,
                callback_message_id,
            )
            .await?;
        }
        "channel" => {
            handle_channel_selection_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                &payload,
                callback_message_id,
            )
            .await?;
        }
        "cancel" => {
            handle_setup_cancel_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                callback_message_id,
            )
            .await?;
        }
        "mode" => {
            handle_setup_mode_callback(state, ports, config, user_id, callback_id, &payload)
                .await?;
        }
        "group" => {
            handle_group_candidate_callback(state, ports, config, user_id, callback_id, &payload)
                .await?;
        }
        "group_confirm" => {
            handle_address_group_confirmation_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                &payload,
                callback_message_id,
            )
            .await?;
        }
        "group_pick" => {
            handle_address_group_pick_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                &payload,
            )
            .await?;
        }
        "back" => {
            handle_setup_back_callback(state, ports, config, user_id, callback_id).await?;
        }
        "fallback" => {
            handle_setup_fallback_callback(state, ports, config, user_id, callback_id).await?;
        }
        _ => {
            answer_callback_query_safe(ports, config, callback_id, Some("Невідома кнопка.")).await;
        }
    }

    Ok(())
}

async fn try_reject_stale_setup_callback(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
    callback_message_id: i32,
    callback_id: &str,
    action: &str,
) -> bool {
    if action == "noop" {
        answer_callback_query_safe(ports, config, callback_id, None).await;
        return true;
    }
    let active_mid = get_active_setup_callback_message_id(session);
    let obsolete = active_mid.is_some_and(|active| callback_message_id != active);
    if callback_message_id > 0 && !obsolete && is_setup_callback_action_current(session, action) {
        return false;
    }
    answer_callback_query_safe(
        ports,
        config,
        callback_id,
        Some("Ця кнопка вже неактуальна. Продовжуйте з останньої картки або відкрийте /setup."),
    )
    .await;
    if obsolete && callback_message_id > 0 {
        retire_inline_controls(ports, config, session.chat_id, callback_message_id).await;
    }
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
async fn handle_group_only_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_message_id: i32,
    callback_id: &str,
    action: &str,
    payload: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    match action {
        "cancel" => {
            handle_setup_cancel_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                callback_message_id,
            )
            .await
        }
        "back" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            if (session.step == SetupStep::AwaitChannel
                || (session.step == SetupStep::AwaitGroupOnly
                    && !session.assistant_address_target.is_empty()
                    && !session.setup_manual_group_key.is_empty()))
                && session.setup_manual_group_key != ALL_GROUPS_SENTINEL
            {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.step = SetupStep::AwaitGroupOnly;
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                show_group_picker(state, ports, config, user_id, "").await
            } else {
                reset_group_only_setup_region(state, user_id);
                render_region_selection(state, ports, config, user_id, None).await
            }
        }
        "region" if session.step == SetupStep::AwaitRegion => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let synthetic = TelegramMessageDto {
                text: Some(payload.to_string()),
                ..TelegramMessageDto::default()
            };
            handle_group_only_setup_step(state, ports, config, user_id, &synthetic).await
        }
        "group" => {
            handle_group_candidate_callback(state, ports, config, user_id, callback_id, payload)
                .await
        }
        "channel" if !group_only_setup_has_address(&session) => {
            handle_channel_selection_callback(
                state,
                ports,
                config,
                user_id,
                callback_id,
                payload,
                callback_message_id,
            )
            .await
        }
        _ => {
            answer_callback_query_safe(
                ports,
                config,
                callback_id,
                Some("Це налаштування лише за групою. Для додавання адреси відкрийте /setup."),
            )
            .await;
            Ok(())
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# setup wizard handler signature"
)]
async fn handle_indexed_callback_selection(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
    expected_step: SetupStep,
    candidates: &[String],
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != expected_step {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Список застарів. Оновіть вибір."),
        )
        .await;
        return Ok(());
    }
    let Ok(idx) = payload.parse::<usize>() else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір.")).await;
        return Ok(());
    };
    let Some(selected) = idx.checked_sub(1).and_then(|i| candidates.get(i)) else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір.")).await;
        return Ok(());
    };
    answer_callback_query_safe(ports, config, callback_id, None).await;

    if expected_step == SetupStep::AwaitCity {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.city = Some(selected.clone());
                sess.step = SetupStep::AwaitStreet;
                sess.street = None;
                sess.house = None;
                sess.street_candidates.clear();
                sess.house_candidates.clear();
                sess.street_catalog.clear();
                sess.street_catalog_key.clear();
                sess.house_catalog.clear();
                sess.house_catalog_key.clear();
                sess.house_filter_query.clear();
                sess.house_page_index = 0;
                sess.house_keyboard_message_id = None;
                sess.await_channel_message_id = None;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        return handle_street_step(state, ports, config, user_id, "").await;
    }

    if expected_step == SetupStep::AwaitStreet {
        let Some((region_id, source_url, include_city)) =
            get_setup_region_context(&session, config)
        else {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                "Сесія налаштування пошкоджена. Надішліть /setup і повторіть.",
                false,
            )
            .await?;
            return Ok(());
        };
        return proceed_to_house_step(
            state,
            ports,
            config,
            user_id,
            selected,
            &region_id,
            &source_url,
            include_city,
        )
        .await;
    }

    let synthetic = TelegramMessageDto {
        text: Some(selected.clone()),
        ..TelegramMessageDto::default()
    };
    handle_setup_step_internal(state, ports, config, user_id, &synthetic).await
}

async fn handle_address_confirmation_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
    callback_message_id: i32,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != SetupStep::AwaitAddressConfirmation {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Підтвердження застаріло. Оновіть вибір."),
        )
        .await;
        return Ok(());
    }

    match payload.trim().to_ascii_lowercase().as_str() {
        "retry_edit" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let confirmed_group = if session.setup_manual_group_key.trim().is_empty() {
                session.setup_suggested_group_key.as_str()
            } else {
                session.setup_manual_group_key.as_str()
            };
            let owns_edit = state
                .borrow()
                .persistent
                .subscriptions
                .get(&session.editing_subscription_id)
                .is_some_and(|sub| sub.owner_user_id == user_id);
            if session.editing_subscription_id.trim().is_empty()
                || is_setup_street_missing(ports, config, &session)
                || session.house.as_deref().is_none_or(|h| h.trim().is_empty())
                || (!confirmed_group.trim().is_empty()
                    && try_normalize_manual_group_key(confirmed_group).is_none())
                || !owns_edit
            {
                send_navigation_failure(
                    state,
                    ports,
                    config,
                    session.chat_id,
                    "Не вдалося відновити підтверджений вибір. Відкрийте графік через /schedule і повторіть редагування.",
                )
                .await?;
                return Ok(());
            }
            apply_edited_address(
                state,
                ports,
                config,
                user_id,
                (callback_message_id > 0).then_some(callback_message_id),
            )
            .await
        }
        "ok" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitAddressGroupConfirmation;
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            send_address_group_confirmation(state, ports, config, user_id).await
        }
        "house" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitHouse;
                    sess.house = None;
                    sess.binding_shared_address_id = 0;
                    sess.setup_manual_group_key.clear();
                    sess.setup_suggested_group_key.clear();
                    sess.setup_line_id.clear();
                    sess.setup_line_label.clear();
                    sess.house_filter_query.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            handle_house_step(state, ports, config, user_id, "").await
        }
        "street" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let optional_street_region = {
                let mut s = state.borrow_mut();
                let mut back_to_city_region: Option<String> = None;
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    let streetless = (sess.street.as_deref() == Some("")
                        || (sess.street_catalog.len() == 1 && sess.street_catalog[0].is_empty()))
                        && sess.city.as_deref().is_some_and(|c| !c.trim().is_empty())
                        && sess.region_id.as_deref().is_some_and(|r| {
                            uses_data_api(ports, config, r) && requires_city(config, r)
                        });
                    sess.binding_shared_address_id = 0;
                    sess.street = None;
                    sess.house = None;
                    sess.setup_manual_group_key.clear();
                    sess.setup_suggested_group_key.clear();
                    sess.setup_line_id.clear();
                    sess.setup_line_label.clear();
                    sess.house_candidates.clear();
                    sess.house_catalog.clear();
                    sess.house_catalog_key.clear();
                    sess.house_filter_query.clear();
                    sess.house_page_index = 0;
                    sess.house_keyboard_message_id = None;
                    if streetless {
                        sess.step = SetupStep::AwaitCity;
                        sess.city = None;
                        sess.street_candidates.clear();
                        sess.street_catalog.clear();
                        sess.street_catalog_key.clear();
                        back_to_city_region = sess.region_id.clone();
                    } else {
                        sess.step = SetupStep::AwaitStreet;
                    }
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
                back_to_city_region
            };
            if let Some(region_id) = optional_street_region {
                prompt_city_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    &region_id,
                    "Оберіть населений пункт:",
                )
                .await
            } else {
                handle_street_step(state, ports, config, user_id, "").await
            }
        }
        "restart" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let wiz_mid = (callback_message_id > 0)
                .then_some(callback_message_id)
                .or(session.setup_wizard_message_id);
            start_setup(
                state,
                ports,
                config,
                session.chat_id,
                session.user_id,
                (!session.editing_subscription_id.is_empty())
                    .then_some(session.editing_subscription_id.as_str()),
                wiz_mid,
                session.manage_return_list_page,
            )
            .await
        }
        _ => {
            answer_callback_query_safe(ports, config, callback_id, Some("Невідома дія.")).await;
            Ok(())
        }
    }
}

async fn handle_setup_cancel_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    callback_message_id: i32,
) -> BotResult<()> {
    answer_callback_query_safe(ports, config, callback_id, Some("Скасовано.")).await;
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let editing_id = session.editing_subscription_id.trim().to_string();
    let is_editing = !editing_id.is_empty();
    let return_page = session.manage_return_list_page.max(0);
    let had_webapp_kbd = session.setup_web_app_keyboard_shown;

    delete_setup_webapp_prompt(state, ports, config, user_id, callback_message_id).await?;
    retire_post_appearance_launches(ports, config, user_id, 0).await?;
    {
        let mut s = state.borrow_mut();
        if s.persistent
            .setup_sessions
            .remove(&user_id.to_string())
            .is_some()
        {
            s.state_dirty = true;
        }
    }

    if is_editing {
        if had_webapp_kbd {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                "Редагування адреси скасовано.",
                true,
            )
            .await?;
        }
        let sub = {
            let s = state.borrow();
            s.persistent
                .subscriptions
                .get(&editing_id)
                .filter(|sub| sub.owner_user_id == user_id)
                .cloned()
        };
        if let Some(subscription) = sub {
            render_manage_chat_actions(
                state,
                ports,
                config,
                session.chat_id,
                &subscription,
                (callback_message_id > 0).then_some(callback_message_id),
                (!had_webapp_kbd).then_some("Редагування адреси скасовано."),
                return_page,
            )
            .await?;
            return Ok(());
        }
        let _ = render_legacy_manage_list(
            state,
            ports,
            config,
            session.chat_id,
            user_id,
            return_page,
            (callback_message_id > 0).then_some(callback_message_id),
            Some("Адресу не знайдено або доступ втрачено."),
        )
        .await?;
        return Ok(());
    }

    let _ = send_main_menu(
        state,
        ports,
        config,
        session.chat_id,
        "Налаштування скасовано.",
    )
    .await?;
    try_delete_message_silently(ports, config, session.chat_id, callback_message_id).await;
    Ok(())
}

async fn handle_setup_mode_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    let Some(region_id) = session
        .region_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Список застарів. Оновіть вибір."),
        )
        .await;
        return Ok(());
    };
    if session.step != SetupStep::AwaitRegionMode {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Список застарів. Оновіть вибір."),
        )
        .await;
        return Ok(());
    }
    answer_callback_query_safe(ports, config, callback_id, None).await;

    match payload.trim().to_ascii_lowercase().as_str() {
        "address" => {
            if is_oe_region(Some(region_id)) {
                return render_setup_mode_selection(state, ports, config, user_id).await;
            }
            if requires_city(config, region_id) {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.step = SetupStep::AwaitCity;
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                prompt_city_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    region_id,
                    "Оберіть населений пункт кнопкою нижче.",
                )
                .await
            } else {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.city = Some(String::new());
                        sess.step = SetupStep::AwaitStreet;
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                handle_street_step(state, ports, config, user_id, "").await
            }
        }
        "group" => {
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitGroupOnly;
                    sess.city = Some(String::new());
                    sess.street = Some(String::new());
                    sess.house = Some(String::new());
                    sess.setup_manual_group_key.clear();
                    sess.setup_suggested_group_key.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            show_group_picker(state, ports, config, user_id, "").await
        }
        "allgroups" => {
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.city = Some(String::new());
                    sess.street = Some(String::new());
                    sess.house = Some(String::new());
                    sess.setup_manual_group_key = ALL_GROUPS_SENTINEL.to_string();
                    sess.setup_suggested_group_key.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            move_to_await_channel_step(state, ports, config, user_id).await
        }
        _ => {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                session.chat_id,
                "Невідомий режим. Оберіть кнопку ще раз.",
                false,
            )
            .await?;
            Ok(())
        }
    }
}

async fn handle_group_candidate_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != SetupStep::AwaitGroupOnly {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Список застарів. Оновіть вибір."),
        )
        .await;
        return Ok(());
    }
    let Ok(idx) = payload.parse::<usize>() else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір.")).await;
        return Ok(());
    };
    let Some(picked) = idx
        .checked_sub(1)
        .and_then(|i| session.group_candidates.get(i))
    else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір.")).await;
        return Ok(());
    };
    answer_callback_query_safe(ports, config, callback_id, None).await;
    if !session.assistant_address_target.is_empty()
        && (session.group_candidates.len() != 1 || session.setup_manual_group_key != *picked)
    {
        let (prompt, rows) = crate::assistant::proposals::group_confirmation(
            config,
            session.region_id.as_deref().unwrap_or(""),
            picked,
            &session.assistant_address_target,
        );
        if send_or_edit_setup_wizard_message(state, ports, config, user_id, &prompt, &rows).await? {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.group_candidates = vec![picked.clone()];
                sess.setup_manual_group_key.clone_from(picked);
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        return Ok(());
    }
    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.setup_manual_group_key = picked.clone();
            sess.city = Some(String::new());
            sess.street = Some(String::new());
            sess.house = Some(String::new());
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    move_to_await_channel_step(state, ports, config, user_id).await
}

#[test]
fn destination_prompt_reflects_group_and_address_visibility() {
    let config = BotRuntimeConfig::default();
    let mut session = SetupSessionState {
        region_id: Some("kyiv".into()),
        setup_manual_group_key: ALL_GROUPS_SENTINEL.into(),
        ..Default::default()
    };
    let all = channel_prompt(&session, &config, "123456");
    assert!(all.contains("Усі групи") && !all.contains("адрес"));
    session.setup_manual_group_key.clear();
    session.setup_suggested_group_key = "GPV18.1".into();
    session.house = Some("4".into());
    let hidden = channel_prompt(&session, &config, "123456");
    assert!(hidden.contains("Група 18.1") && hidden.contains("адресу буде приховано"));
    session.web_app_preferences = Some(dtek_core::models::SetupWebAppPreferences {
        show_address_line: Some(true),
        ..Default::default()
    });
    assert!(channel_prompt(&session, &config, "123456").contains("видно повну адресу"));
    if let Some(prefs) = session.web_app_preferences.as_mut() {
        prefs.custom_address_text = Some("Моя назва".into());
    }
    assert!(channel_prompt(&session, &config, "123456").contains("ваша назва"));
    session.editing_subscription_id = "move".into();
    let moved = channel_prompt(&session, &config, "123456");
    assert!(moved.contains("адресу буде приховано") && moved.contains("замінить попередній"));
}

#[test]
fn automatic_group_needs_live_lines_even_when_a_fallback_matches() {
    use dtek_core::models::DtekDataApiScheduleFallback;
    let mut row = DtekDataApiSubscription {
        schedule_fallback: Some(DtekDataApiScheduleFallback {
            groups: vec!["GPV1.2".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(confirmed_setup_address_lines(&row).is_empty());
    assert!(!confirmed_line_matches(&SetupSessionState::default(), &[]));
    row.state = Some(serde_json::json!({"lines":[{"id":"1", "group":"GPV1.2"}]}));
    assert_eq!(confirmed_setup_address_lines(&row).len(), 1);
    row.state = Some(serde_json::json!({
        "lines":[{"id":"1", "group":"GPV1.2"}],
        "schedule_status":{"availability":"unavailable", "reason":"schedule_not_published"}
    }));
    assert_eq!(confirmed_setup_address_lines(&row).len(), 1);
    row.availability = Some("waiting".into());
    assert!(confirmed_setup_address_lines(&row).is_empty());
    row.availability = None;
    row.is_stale = true;
    assert!(confirmed_setup_address_lines(&row).is_empty());
    row.is_stale = false;
    row.state = Some(
        serde_json::json!({"lines":[{"id":"1", "group":"GPV1.2", "schedule":{"context_only":true}}]}),
    );
    assert!(confirmed_setup_address_lines(&row).is_empty());
}

#[test]
fn assistant_requires_new_confirmation_when_the_selected_line_changes() {
    let mut session = SetupSessionState {
        assistant_address_target: "private".into(),
        setup_line_id: "a".into(),
        setup_suggested_group_key: "GPV1.2".into(),
        ..Default::default()
    };
    let line = |id: &str, key: &str| SetupAddressLine {
        id: id.into(),
        label: "Лінія".into(),
        group_key: key.into(),
        group_label: key.into(),
    };
    assert!(assistant_auto_group(&session));
    assert!(confirmed_line_matches(
        &session,
        &[line("b", "2.1"), line("a", "1.2")]
    ));
    assert!(!confirmed_line_matches(&session, &[line("a", "GPV2.1")]));
    assert!(!confirmed_line_matches(&session, &[line("b", "1.2")]));
    assert!(!confirmed_line_matches(&session, &[]));
    assert!(!confirmed_line_matches(
        &session,
        &[line("a", "1.2"), line("a", "1.2")]
    ));
    session.setup_manual_group_key = "GPV3.1".into();
    assert!(!assistant_auto_group(&session));
}

fn assistant_auto_group(session: &SetupSessionState) -> bool {
    !session.assistant_address_target.trim().is_empty()
        && !session.group_only_setup
        && session.setup_manual_group_key.trim().is_empty()
}

fn confirmed_line_matches(session: &SetupSessionState, lines: &[SetupAddressLine]) -> bool {
    let expected = session.setup_suggested_group_key.trim();
    if lines.is_empty() || expected.is_empty() {
        return false;
    }
    let mut matching = lines.iter().filter(|line| {
        line.id == session.setup_line_id || (session.setup_line_id.is_empty() && lines.len() == 1)
    });
    matching.next().is_some_and(|line| {
        try_normalize_manual_group_key(expected).is_some_and(|group| {
            try_normalize_manual_group_key(&line.group_key).as_ref() == Some(&group)
        })
    }) && matching.next().is_none()
}

async fn reconfirm_changed_group(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
    lines: Vec<SetupAddressLine>,
    row_id: Option<i64>,
) -> BotResult<bool> {
    let user_id = session.user_id;
    {
        let mut s = state.borrow_mut();
        let Some(live) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(true);
        };
        if live.setup_view_revision != session.setup_view_revision
            || live.step != session.step
            || live.updated_at_utc != session.updated_at_utc
        {
            return Ok(true);
        }
        if confirmed_line_matches(live, &lines) {
            return Ok(false);
        }
        if let Some(id) = row_id {
            live.binding_shared_address_id = id;
        }
        live.step = SetupStep::AwaitAddressGroupConfirmation;
        live.channel_link_code.clear();
        live.setup_suggested_group_key.clear();
        live.setup_line_id.clear();
        live.setup_line_label.clear();
        live.updated_at_utc = Utc::now();
        s.state_dirty = true;
    }
    show_address_group_confirmation(state, ports, config, user_id, Some(lines)).await?;
    save_state_snapshot(state, ports, config).await?;
    Ok(true)
}

async fn handle_address_group_confirmation_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
    callback_message_id: i32,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != SetupStep::AwaitAddressGroupConfirmation {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Підтвердження застаріло. Оновіть вибір."),
        )
        .await;
        return Ok(());
    }

    let action = payload.trim().to_ascii_lowercase();
    if let Some(token) = payload.trim().strip_prefix("line:") {
        let lines = try_resolve_setup_address_lines(ports, config, &session).await;
        let mut matching = lines.iter().filter(|line| setup_line_token(line) == token);
        if let Some(chosen) = matching.next().filter(|_| matching.next().is_none()) {
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.setup_suggested_group_key = chosen.group_key.clone();
                    sess.setup_line_id = chosen.id.clone();
                    sess.setup_line_label = chosen.label.clone();
                    sess.setup_manual_group_key.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            answer_callback_query_safe(
                ports,
                config,
                callback_id,
                Some(&format!("Обрано {}", chosen.label)),
            )
            .await;
            return show_address_group_confirmation(state, ports, config, user_id, None).await;
        }
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Лінії змінилися. Оберіть ще раз."),
        )
        .await;
        return show_address_group_confirmation(state, ports, config, user_id, Some(lines)).await;
    }

    if action == "choose_line" {
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                sess.setup_suggested_group_key.clear();
                sess.setup_line_id.clear();
                sess.setup_line_label.clear();
                sess.setup_manual_group_key.clear();
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        answer_callback_query_safe(ports, config, callback_id, None).await;
        return send_address_group_confirmation(state, ports, config, user_id).await;
    }

    match action.as_str() {
        "ok" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            if !session.group_only_setup && session.setup_manual_group_key.trim().is_empty() {
                let lines = try_resolve_setup_address_lines(ports, config, &session).await;
                if reconfirm_changed_group(state, ports, config, &session, lines, None).await? {
                    return Ok(());
                }
            }
            if should_apply_edited_address(Some(&session.editing_subscription_id)) {
                apply_edited_address(
                    state,
                    ports,
                    config,
                    user_id,
                    (callback_message_id > 0).then_some(callback_message_id),
                )
                .await
            } else {
                move_to_await_channel_step(state, ports, config, user_id).await
            }
        }
        "manual" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitAddressGroupSelection;
                    sess.group_candidates.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            show_group_picker(state, ports, config, user_id, "").await
        }
        _ => {
            answer_callback_query_safe(ports, config, callback_id, Some("Невідома дія.")).await;
            Ok(())
        }
    }
}

async fn handle_address_group_pick_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != SetupStep::AwaitAddressGroupSelection {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Список застарів. Оновіть вибір."),
        )
        .await;
        return Ok(());
    }
    let Ok(idx) = payload.parse::<usize>() else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір.")).await;
        return Ok(());
    };
    let Some(picked) = idx
        .checked_sub(1)
        .and_then(|i| session.group_candidates.get(i))
    else {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний вибір.")).await;
        return Ok(());
    };
    answer_callback_query_safe(ports, config, callback_id, None).await;
    {
        let mut s = state.borrow_mut();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            sess.setup_manual_group_key = picked.clone();
            sess.step = SetupStep::AwaitAddressGroupConfirmation;
            sess.group_candidates.clear();
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
        }
    }
    send_address_group_confirmation(state, ports, config, user_id).await
}

async fn handle_channel_selection_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
    payload: &str,
    callback_message_id: i32,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    if session.step != SetupStep::AwaitChannel {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Кнопка застаріла. Надішліть /setup."),
        )
        .await;
        return Ok(());
    }
    if setup_destination(&session) == "channel" || !payload.trim().eq_ignore_ascii_case("private") {
        answer_callback_query_safe(ports, config, callback_id, Some("Невірний варіант чату."))
            .await;
        return Ok(());
    }
    answer_callback_query_safe(ports, config, callback_id, Some("Підключаю чат з ботом...")).await;

    let synthetic = TelegramMessageDto {
        sender_chat: Some(TelegramChatDto {
            id: session.chat_id,
            chat_type: Some("private".to_string()),
            ..TelegramChatDto::default()
        }),
        ..TelegramMessageDto::default()
    };
    let saved =
        finalize_subscription(state, ports, config, user_id, &synthetic, false, true, None).await?;
    if saved {
        try_delete_message_silently(ports, config, session.chat_id, callback_message_id).await;
    }
    Ok(())
}

async fn handle_setup_back_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
) -> BotResult<()> {
    let Some(session) = read_session(state, user_id) else {
        return Ok(());
    };
    match session.step {
        SetupStep::AwaitRegion => {
            answer_callback_query_safe(ports, config, callback_id, Some("Це перший крок.")).await;
            Ok(())
        }
        SetupStep::AwaitRegionMode | SetupStep::AwaitCity => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitRegion;
                    sess.region_id = None;
                    sess.city = None;
                    sess.street = None;
                    sess.house = None;
                    sess.setup_manual_group_key.clear();
                    sess.setup_suggested_group_key.clear();
                    sess.group_candidates.clear();
                    clear_address_candidates(sess);
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            render_region_selection(state, ports, config, user_id, None).await
        }
        SetupStep::AwaitStreet => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            if let Some(region_id) = session
                .region_id
                .as_deref()
                .filter(|r| requires_city(config, r))
            {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.step = SetupStep::AwaitCity;
                        sess.street = None;
                        sess.house = None;
                        sess.street_candidates.clear();
                        sess.house_candidates.clear();
                        sess.street_catalog.clear();
                        sess.street_catalog_key.clear();
                        sess.house_catalog.clear();
                        sess.house_catalog_key.clear();
                        sess.house_filter_query.clear();
                        sess.house_page_index = 0;
                        sess.house_keyboard_message_id = None;
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                prompt_city_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    region_id,
                    "Оберіть населений пункт кнопкою нижче.",
                )
                .await
            } else {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.step = SetupStep::AwaitRegion;
                        sess.region_id = None;
                        sess.city = None;
                        sess.street = None;
                        sess.house = None;
                        clear_address_candidates(sess);
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                render_region_selection(state, ports, config, user_id, None).await
            }
        }
        SetupStep::AwaitHouse => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let optional_street_region = {
                let mut s = state.borrow_mut();
                let mut back_to_city_region: Option<String> = None;
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    let streetless = (sess.street.as_deref() == Some("")
                        || (sess.street_catalog.len() == 1 && sess.street_catalog[0].is_empty()))
                        && sess.city.as_deref().is_some_and(|c| !c.trim().is_empty())
                        && sess.region_id.as_deref().is_some_and(|r| {
                            uses_data_api(ports, config, r) && requires_city(config, r)
                        });
                    sess.binding_shared_address_id = 0;
                    sess.house = None;
                    sess.house_candidates.clear();
                    sess.house_catalog.clear();
                    sess.house_catalog_key.clear();
                    sess.house_filter_query.clear();
                    sess.house_page_index = 0;
                    sess.house_keyboard_message_id = None;
                    if streetless {
                        sess.step = SetupStep::AwaitCity;
                        sess.city = None;
                        sess.street = None;
                        sess.street_candidates.clear();
                        sess.street_catalog.clear();
                        sess.street_catalog_key.clear();
                        back_to_city_region = sess.region_id.clone();
                    } else {
                        sess.step = SetupStep::AwaitStreet;
                    }
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
                back_to_city_region
            };
            if let Some(region_id) = optional_street_region {
                prompt_city_selection(
                    state,
                    ports,
                    config,
                    user_id,
                    &region_id,
                    "Оберіть населений пункт:",
                )
                .await
            } else {
                handle_street_step(state, ports, config, user_id, "").await
            }
        }
        SetupStep::AwaitGroupOnly => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitRegionMode;
                    sess.setup_manual_group_key.clear();
                    sess.group_candidates.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            render_setup_mode_selection(state, ports, config, user_id).await
        }
        SetupStep::AwaitAddressConfirmation => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitHouse;
                    sess.house = None;
                    sess.binding_shared_address_id = 0;
                    sess.setup_manual_group_key.clear();
                    sess.setup_suggested_group_key.clear();
                    sess.setup_line_id.clear();
                    sess.setup_line_label.clear();
                    sess.house_page_index = 0;
                    sess.house_keyboard_message_id = None;
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            handle_house_step(state, ports, config, user_id, "").await
        }
        SetupStep::AwaitAddressGroupConfirmation => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            if session.binding_shared_address_id > 0 && !session.editing_subscription_id.is_empty()
            {
                let local = state
                    .borrow()
                    .persistent
                    .subscriptions
                    .get(&session.editing_subscription_id)
                    .filter(|sub| sub.owner_user_id == user_id)
                    .cloned();
                if let Some(local) = local {
                    let keep = session.setup_wizard_message_id;
                    close_setup_session(
                        state,
                        ports,
                        config,
                        user_id,
                        user_id,
                        keep.unwrap_or(0),
                        false,
                    )
                    .await?;
                    return crate::data_api::manage::show_reusable_addresses(
                        ports,
                        config,
                        &local,
                        session.manage_return_list_page,
                        0,
                        keep,
                    )
                    .await;
                }
            }
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitAddressConfirmation;
                    sess.setup_manual_group_key.clear();
                    sess.group_candidates.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            send_address_confirmation(state, ports, config, user_id).await
        }
        SetupStep::AwaitAddressGroupSelection => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitAddressGroupConfirmation;
                    sess.group_candidates.clear();
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            send_address_group_confirmation(state, ports, config, user_id).await
        }
        SetupStep::AwaitChannel => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            if session.setup_manual_group_key == ALL_GROUPS_SENTINEL {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.step = SetupStep::AwaitRegionMode;
                        sess.setup_manual_group_key.clear();
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                return render_setup_mode_selection(state, ports, config, user_id).await;
            }
            if should_return_to_group_only_from_channel(
                Some(&session.setup_manual_group_key),
                session.street.as_deref(),
                session.house.as_deref(),
            ) {
                {
                    let mut s = state.borrow_mut();
                    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                        sess.step = SetupStep::AwaitGroupOnly;
                        sess.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                    }
                }
                return show_group_picker(state, ports, config, user_id, "").await;
            }
            {
                let mut s = state.borrow_mut();
                if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                    sess.step = SetupStep::AwaitAddressGroupConfirmation;
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                }
            }
            send_address_group_confirmation(state, ports, config, user_id).await
        }
    }
}

async fn handle_setup_fallback_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    callback_id: &str,
) -> BotResult<()> {
    answer_callback_query_safe(ports, config, callback_id, None).await;
    let retire_target = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        let target = if !sess.setup_web_app_keyboard_shown {
            sess.setup_web_app_message_id
                .filter(|&id| id > 0 && Some(id) != sess.setup_wizard_message_id)
                .map(|id| (sess.chat_id, id))
        } else {
            None
        };
        sess.setup_web_app_message_id = None;
        sess.setup_web_app_launch_id.clear();
        sess.setup_web_app_launch_consumed = true;
        sess.step = SetupStep::AwaitRegion;
        sess.use_chat_fallback_mode = true;
        sess.region_id = None;
        sess.city = None;
        sess.street = None;
        sess.house = None;
        sess.binding_shared_address_id = 0;
        sess.setup_manual_group_key.clear();
        sess.setup_suggested_group_key.clear();
        sess.setup_line_id.clear();
        sess.setup_line_label.clear();
        sess.group_candidates.clear();
        clear_address_candidates(sess);
        sess.updated_at_utc = Utc::now();
        s.state_dirty = true;
        target
    };

    if let Some((chat_id, mid)) = retire_target {
        retire_inline_controls(ports, config, chat_id, mid).await;
    }

    render_region_selection(state, ports, config, user_id, None).await
}
