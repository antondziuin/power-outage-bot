//! Private chat command routing (`/start`, `/menu`, `/settings`, `/setup`, `/edit`,
//! `/setgroup`, `/cancel`, `/status`, `/manage`, `/channels`, `/sync`, `/help`,
//! `/menu_advanced_on`, `/menu_advanced_off`).
//!
//! Ported from `CommandRouting.cs` and `HostedService.cs` (`SendStatusAsync`,
//! `SendHelpAsync`, `HandleManageCommandAsync`, `HandleEditCommandAsync`,
//! `HandleSetGroupCommandAsync`, `SendOwnedChatsListAsync`), without `WidgetsBeta` (ADR-004).

use std::cell::RefCell;
use std::rc::Rc;

use chrono::Utc;

use dtek_core::models::ChannelSubscriptionState;

use crate::error::BotResult;
use crate::fsm::helpers::{
    build_manage_chat_button_text, build_manage_chat_display_name, format_group_value_for_ui,
    has_automatic_group_address, leave_all_groups_mode, owned_subscriptions_sorted,
    publication_button_hint, queue_interactive_sync, remember_owner_notified_sync_error,
    resolve_subscription_group_text_for_ui, send_interactive_sync_notice,
    send_or_edit_inline_keyboard, send_private_text_safe, try_build_topic_display_text,
    try_resolve_owned_subscription_key, LOCAL_PUBLICATION_NOTICE, MANAGE_LIST_PAGE_SIZE,
};
use crate::fsm::manage::{
    enable_automatic_group, render_legacy_manage_list, render_manage_chat_actions,
};
use crate::fsm::navigation::{
    delete_setup_webapp_prompt, navigate_to_manage_list, navigate_to_settings,
    retire_post_appearance_launches, return_to_main_menu, send_main_menu,
};
use crate::fsm::setup_wizard::{get_active_setup_callback_message_id, start_setup};
use crate::outage_text::{
    build_manual_group_label, is_source_sync_error, SOURCE_UNAVAILABLE_OWNER_NOTICE,
};
use crate::parsing::{
    build_manage_target_payload, sanitize_for_telegram_html, try_normalize_manual_group_key,
    MAIN_MENU_ASSISTANT_BUTTON, MAIN_MENU_MANAGE_BUTTON, MAIN_MENU_SETTINGS_BUTTON,
};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton};
use crate::state::BotRuntimeState;

const START_WELCOME_TEXT: &str =
    "Вітаю! Допоможу отримувати графіки відключень за вашою адресою.\n\n\
Натисніть «⚙️ Налаштування» → «Нове підключення». Майстер проведе вас крок за кроком.\n\n\
Уже налаштували? Ваші збережені адреси — у розділі «📋 Мої адреси».";

/// Sends the user's current subscription status summary (`/status`, `HostedService.cs:9164-9222`).
pub async fn send_status(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
) -> BotResult<()> {
    let items = {
        let s = state.borrow();
        owned_subscriptions_sorted(&s, user_id)
    };

    if items.is_empty() {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Надсилання графіків ще не налаштовано. Натисніть «Додати адресу», щоб почати.",
            false,
        )
        .await?;
        return Ok(());
    }

    let mut body = String::from("Надсилання графіків:\n\n");
    for item in &items {
        let group_text = resolve_subscription_group_text_for_ui(item, "невідомо");
        let icon = if item.enabled { "✅" } else { "⏸" };
        let display_name = build_manage_chat_display_name(item);
        body.push_str(&format!(
            "{icon} {}\n",
            sanitize_for_telegram_html(&display_name)
        ));
        if let Some(topic_text) = try_build_topic_display_text(item) {
            body.push_str(&format!(
                "  Тема: {}\n",
                sanitize_for_telegram_html(&topic_text)
            ));
        }
        body.push_str(&format!(
            "  адреса: {}\n",
            sanitize_for_telegram_html(&item.address_label)
        ));
        body.push_str(&format!(
            "  група: {}\n",
            sanitize_for_telegram_html(&group_text)
        ));
        if let Some(err) = item
            .last_sync_error
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            if is_source_sync_error(Some(err)) {
                body.push_str(&format!("  {SOURCE_UNAVAILABLE_OWNER_NOTICE}\n"));
            } else {
                body.push_str(&format!("  помилка: {}\n", sanitize_for_telegram_html(err)));
            }
        }
        body.push('\n');
    }

    let mut text = crate::admin::truncate_diagnostic_text(body.trim(), 3900);
    if text.chars().count() < 3800 {
        text.push_str("\n\nКеруйте надсиланням у «Канали/групи» (/channels).");
    }

    let _ = send_private_text_safe(state, ports, config, chat_id, &text, false).await?;
    Ok(())
}

/// Sends the help message with the main menu keyboard (`/help`, `HostedService.cs:9866-9922`).
pub async fn send_help(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
) -> BotResult<()> {
    let advanced_menu_enabled = state.borrow().is_advanced_menu_enabled(user_id);
    let mut lines: Vec<String> = vec![
        "❓ Допомога".to_string(),
        String::new(),
        "Щоб почати, натисніть «⚙️ Налаштування» → «Нове підключення».".to_string(),
        "1. Оберіть свою адресу.".to_string(),
        "2. Вкажіть, куди надсилати графіки: сюди, у групу або канал.".to_string(),
        "3. Оберіть сповіщення та підтвердьте налаштування.".to_string(),
        String::new(),
        format!("{MAIN_MENU_MANAGE_BUTTON} — ваші збережені адреси."),
        format!("{MAIN_MENU_SETTINGS_BUTTON} — нові підключення та зміна вже налаштованих."),
        format!("{MAIN_MENU_ASSISTANT_BUTTON} — відкрийте й пишіть питання звичайними повідомленнями: графіки, історія та допомога з вашими адресами."),
        String::new(),
        "Графіки надходитимуть автоматично. Команди запам’ятовувати не потрібно.".to_string(),
        "/cancel — вийти з незавершеного налаштування.".to_string(),
    ];

    if advanced_menu_enabled {
        lines.push(String::new());
        lines.push("Додаткові команди:".to_string());
        lines.push("/status — стан підписок.".to_string());
        lines.push("/api — API та MQTT (Home Assistant).".to_string());
        lines.push("/sync — оновити графіки.".to_string());
        lines.push(
            "У помічнику: «Новий діалог» очищує розмову, «Головне меню» завершує її.".to_string(),
        );
        lines.push("/edit [id] — змінити адресу підключення.".to_string());
        lines.push(
            "/setgroup [id] [x.y|auto] — змінити групу (id можна пропустити, якщо підключення одне)."
                .to_string(),
        );
        if config.is_admin(user_id) {
            lines.push("/admin - адмін-режим (користувачі та адреси).".to_string());
            lines.push(
                "/schedaudit [limit] [sub=ID] - перегляд і експорт збережених resolved schedule."
                    .to_string(),
            );
            lines.push("/schedreplay - список адрес з replay, кнопки 1д/2д/весь час.".to_string());
            lines.push(
                "/schedreplay [limit] [sub=ID] [chat=ID] [thread=ID] - replay змін графіка, додаткової інформації та зображень графіка в тестовий чат."
                    .to_string(),
            );
            lines.push(
                "/schedbackfill_cancel [days=3|hours=3] [sub=ID] [dry=1] - one-off backfill сповіщень про скасування погодинних відключень."
                    .to_string(),
            );
        }
    } else {
        lines.push(String::new());
        lines.push("Додаткові дії — у «Налаштування» → «Додаткові можливості».".to_string());
    }

    let text = lines.join("\n");
    let _ = send_main_menu(state, ports, config, chat_id, &text).await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# SendOwnedChatsListAsync signature"
)]
async fn send_owned_chats_list(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    owned: &[ChannelSubscriptionState],
    header: &str,
    footer: &str,
    item_manage_action: Option<&str>,
) -> BotResult<()> {
    let encoded_footer = sanitize_for_telegram_html(footer);
    let max_body_len = 3800usize
        .saturating_sub(encoded_footer.chars().count())
        .max(400);
    let mut body = format!("{}\n\n", sanitize_for_telegram_html(header));

    for item in owned {
        let mut block = format!(
            "• {}\n  id: {}\n  chat_id: {}\n",
            sanitize_for_telegram_html(&item.channel_display_name),
            sanitize_for_telegram_html(&item.subscription_id),
            sanitize_for_telegram_html(&item.channel_chat_id),
        );
        if let Some(topic) = try_build_topic_display_text(item) {
            block.push_str(&format!(
                "  topic: {}\n",
                sanitize_for_telegram_html(&topic)
            ));
        }
        block.push_str(&format!(
            "  адреса: {}\n\n",
            sanitize_for_telegram_html(&item.address_label)
        ));

        if body.chars().count() + block.chars().count() > max_body_len {
            body.push_str("...\n\n");
            break;
        }
        body.push_str(&block);
    }

    body.push_str(&encoded_footer);
    let text = body.trim().to_string();

    if let Some(action) = item_manage_action.filter(|a| !a.trim().is_empty()) {
        let mut rows: Vec<Vec<InlineButton>> = Vec::new();
        for item in owned.iter().take(MANAGE_LIST_PAGE_SIZE) {
            let callback = format!(
                "manage:{action}:{}",
                build_manage_target_payload(&item.subscription_id, 0)
            );
            if callback.len() <= 64 {
                let hint = publication_button_hint(item, owned);
                let label = build_manage_chat_button_text(
                    item,
                    (!hint.is_empty()).then_some(hint.as_str()),
                );
                rows.push(vec![InlineButton::callback(label, callback)]);
            }
        }
        rows.push(vec![
            InlineButton::callback("📣 Канали/групи", "manage:list:0"),
            InlineButton::callback("🏠 Головне меню", "manage:menu:0"),
        ]);
        if send_or_edit_inline_keyboard(state, ports, config, chat_id, None, &text, &rows).await? {
            return Ok(());
        }
    }

    let _ = send_private_text_safe(state, ports, config, chat_id, &text, false).await?;
    Ok(())
}

async fn handle_edit_command(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    args: &str,
) -> BotResult<()> {
    let owned = {
        let s = state.borrow();
        owned_subscriptions_sorted(&s, user_id)
    };

    if owned.is_empty() {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Немає підключень для зміни адреси. Відкрийте «Канали/групи» (/channels), щоб налаштувати надсилання.",
            false,
        )
        .await?;
        return Ok(());
    }

    let target = args.trim();
    if target.is_empty() {
        send_owned_chats_list(
            state,
            ports,
            config,
            chat_id,
            &owned,
            "Оберіть підключення, для якого потрібно змінити адресу:",
            "Натисніть кнопку нижче або надішліть: /edit <id>",
            Some("edit"),
        )
        .await?;
        return Ok(());
    }

    let sub_key = match try_resolve_owned_subscription_key(&owned, target) {
        Ok(key) => key,
        Err(err) => {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                chat_id,
                &format!("Не вдалося знайти вашу адресу. {err}"),
                false,
            )
            .await?;
            return Ok(());
        }
    };

    let subscription = {
        let s = state.borrow();
        s.persistent
            .subscriptions
            .get(&sub_key)
            .filter(|sub| sub.owner_user_id == user_id)
            .cloned()
    };
    let Some(subscription) = subscription else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Не вдалося знайти вашу адресу. Перевірте id у /status або відкрийте /manage.",
            false,
        )
        .await?;
        return Ok(());
    };

    let _ = send_private_text_safe(
        state,
        ports,
        config,
        chat_id,
        &format!(
            "Редагуємо адресу для {} ({}).",
            sanitize_for_telegram_html(&subscription.channel_display_name),
            sanitize_for_telegram_html(&subscription.channel_chat_id)
        ),
        false,
    )
    .await?;

    start_setup(
        state,
        ports,
        config,
        chat_id,
        user_id,
        Some(&subscription.subscription_id),
        None,
        0,
    )
    .await
}

async fn handle_setgroup_command(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    args: &str,
) -> BotResult<()> {
    let owned = {
        let s = state.borrow();
        owned_subscriptions_sorted(&s, user_id)
    };

    if owned.is_empty() {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Немає підключень для зміни групи. Відкрийте «Канали/групи» (/channels), щоб налаштувати надсилання.",
            false,
        )
        .await?;
        return Ok(());
    }

    let normalized_args = args.trim();
    if normalized_args.is_empty() {
        let footer = if owned.len() == 1 {
            "Натисніть кнопку нижче або надішліть: /setgroup <x.y|auto>\nПриклад: /setgroup 3.2"
        } else {
            "Натисніть кнопку нижче або надішліть: /setgroup <id> <x.y|auto>\nПриклад: /setgroup A1B2C3 3.2"
        };
        send_owned_chats_list(
            state,
            ports,
            config,
            chat_id,
            &owned,
            "Оберіть підключення, для якого потрібно змінити групу:",
            footer,
            Some("group_change"),
        )
        .await?;
        return Ok(());
    }

    let parts: Vec<&str> = normalized_args.splitn(2, char::is_whitespace).collect();
    let (subscription_id, group_input) = match parts.as_slice() {
        [only_arg] => {
            let [single_owned] = owned.as_slice() else {
                send_owned_chats_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    &owned,
                    "У вас кілька підключень, тому оберіть потрібне кнопкою або вкажіть id:",
                    "Формат: /setgroup <id> <x.y|auto>\nПриклад: /setgroup A1B2C3 3.2",
                    Some("group_change"),
                )
                .await?;
                return Ok(());
            };
            (single_owned.subscription_id.clone(), only_arg.trim())
        }
        [selector_arg, group_arg] => {
            let key = match try_resolve_owned_subscription_key(&owned, selector_arg.trim()) {
                Ok(k) => k,
                Err(err) => {
                    let _ = send_private_text_safe(
                        state,
                        ports,
                        config,
                        chat_id,
                        &format!("Не вдалося знайти вашу адресу. {err}"),
                        false,
                    )
                    .await?;
                    return Ok(());
                }
            };
            (key, group_arg.trim())
        }
        _ => return Ok(()),
    };

    let subscription = {
        let s = state.borrow();
        s.persistent
            .subscriptions
            .get(&subscription_id)
            .filter(|sub| sub.owner_user_id == user_id)
            .cloned()
    };
    let Some(subscription) = subscription else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Не вдалося знайти вашу адресу. Перевірте id у /status або відкрийте /manage.",
            false,
        )
        .await?;
        return Ok(());
    };

    if group_input.eq_ignore_ascii_case("auto") || group_input.eq_ignore_ascii_case("clear") {
        if !has_automatic_group_address(&subscription) {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                chat_id,
                "Для автовизначення потрібна адреса будинку. Збережену групу залишено без змін. Оберіть іншу групу або додайте адресу через «📋 Адреси».",
                false,
            )
            .await?;
            return Ok(());
        }
        let notice = enable_automatic_group(state, ports, config, &subscription_id, None).await;
        send_interactive_sync_notice(state, ports, config, chat_id, &notice).await?;
        return Ok(());
    }

    let Some(normalized_group) = try_normalize_manual_group_key(group_input) else {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Не вдалося розпізнати групу. Введіть у форматі 3.2 або 1.1.",
            false,
        )
        .await?;
        return Ok(());
    };

    {
        let mut s = state.borrow_mut();
        if let Some(sub) = s.persistent.subscriptions.get_mut(&subscription_id) {
            leave_all_groups_mode(config, sub, Some(&normalized_group));
            sub.manual_group_key = Some(normalized_group.clone());
            sub.group_key = Some(normalized_group.clone());
            sub.group_label = Some(build_manual_group_label(&normalized_group));
            if !has_automatic_group_address(sub) {
                sub.address_label = crate::outage_text::build_group_only_address_label(
                    Some(&config.region_display_name(&sub.region_id)),
                    &normalized_group,
                );
            }
            remember_owner_notified_sync_error(sub);
            sub.last_sync_error = None;
            sub.updated_at_utc = Utc::now();
            s.state_dirty = true;
            s.publish_snapshot();
        }
    }

    let queued_notice = queue_interactive_sync(
        state,
        ports,
        config,
        chat_id,
        user_id,
        Some(&subscription_id),
        false,
        "sync",
    )
    .await;
    let formatted_group = format_group_value_for_ui(Some(&normalized_group), &normalized_group);
    send_interactive_sync_notice(
        state,
        ports,
        config,
        chat_id,
        &format!("Збережено групу {formatted_group}. {queued_notice}"),
    )
    .await
}

/// Routes a normalized private chat slash command handled by the core FSM
/// (`CommandRouting.cs:13-325`).
///
/// Returns `Ok(true)` if the command was handled by the FSM, or `Ok(false)` for commands owned
/// by sibling subsystems (`/admin`, `/ask`, `/gpt`, `/newchat`, `/resetgpt`, `/api`, `/cabinet`,
/// `/mqtt`, `/schedaudit`, `/schedreplay`, `/schedbackfill_cancel`, `/schedreplaylist`) or
/// unrecognized commands.
pub async fn handle_private_command(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    command: &str,
    command_args: &str,
) -> BotResult<bool> {
    let normalized = command.trim().to_ascii_lowercase();

    // Commands delegated to sibling modules (assistant, admin, data_api cabinet, schedule audit).
    if matches!(
        normalized.as_str(),
        "/ask"
            | "/gpt"
            | "/newchat"
            | "/resetgpt"
            | "/api"
            | "/cabinet"
            | "/mqtt"
            | "/admin"
            | "/schedaudit"
            | "/schedreplay"
            | "/schedbackfill_cancel"
            | "/schedreplaylist"
    ) {
        return Ok(false);
    }

    // Only clear navigation / broadcast state when we actually own the command.
    let is_fsm_command = matches!(
        normalized.as_str(),
        "/menu"
            | "/start"
            | "/settings"
            | "/setup"
            | "/edit"
            | "/setgroup"
            | "/cancel"
            | "/status"
            | "/manage"
            | "/channels"
            | "/sync"
            | "/help"
            | "/menu_advanced_on"
            | "/menu_advanced_off"
    );
    if !is_fsm_command {
        return Ok(false);
    }

    {
        let mut s = state.borrow_mut();
        s.set_assistant_mode_enabled(user_id, false);
        if normalized != "/cancel" {
            s.pending_admin_broadcasts.remove(&user_id);
        }
    }

    let session_key = user_id.to_string();

    match normalized.as_str() {
        "/menu" => {
            let _ = return_to_main_menu(state, ports, config, chat_id, user_id, 0, "Головне меню:")
                .await?;
            Ok(true)
        }
        "/start" => {
            let _ = return_to_main_menu(
                state,
                ports,
                config,
                chat_id,
                user_id,
                0,
                START_WELCOME_TEXT,
            )
            .await?;
            Ok(true)
        }
        "/settings" => {
            let _ = navigate_to_settings(state, ports, config, chat_id, user_id, None).await?;
            Ok(true)
        }
        "/setup" => {
            start_setup(state, ports, config, chat_id, user_id, None, None, 0).await?;
            Ok(true)
        }
        "/edit" => {
            handle_edit_command(state, ports, config, chat_id, user_id, command_args).await?;
            Ok(true)
        }
        "/setgroup" => {
            handle_setgroup_command(state, ports, config, chat_id, user_id, command_args).await?;
            Ok(true)
        }
        "/cancel" => {
            let (had_broadcast, active_session) = {
                let mut s = state.borrow_mut();
                let had_bc = s.pending_admin_broadcasts.remove(&user_id).is_some();
                let sess = s.persistent.setup_sessions.get(&session_key).cloned();
                (had_bc, sess)
            };

            let editing_sub_id = active_session
                .as_ref()
                .map(|s| s.editing_subscription_id.trim().to_string())
                .unwrap_or_default();
            let is_editing = !editing_sub_id.is_empty();
            let return_list_page = active_session
                .as_ref()
                .map(|s| s.manage_return_list_page.max(0))
                .unwrap_or(0);
            let had_webapp_keyboard = active_session
                .as_ref()
                .is_some_and(|s| s.setup_web_app_keyboard_shown);

            if active_session.is_some() {
                delete_setup_webapp_prompt(state, ports, config, user_id, 0).await?;
            }
            retire_post_appearance_launches(ports, config, user_id, 0).await?;

            let was_canceled = {
                let mut s = state.borrow_mut();
                let removed = s.persistent.setup_sessions.remove(&session_key).is_some();
                if removed {
                    s.state_dirty = true;
                }
                removed
            };

            if was_canceled && is_editing {
                if had_webapp_keyboard {
                    let _ = send_private_text_safe(
                        state,
                        ports,
                        config,
                        chat_id,
                        "Редагування адреси скасовано.",
                        true,
                    )
                    .await?;
                }

                let existing = {
                    let s = state.borrow();
                    s.persistent
                        .subscriptions
                        .get(&editing_sub_id)
                        .filter(|sub| sub.owner_user_id == user_id)
                        .cloned()
                };
                if let Some(sub) = existing {
                    render_manage_chat_actions(
                        state,
                        ports,
                        config,
                        chat_id,
                        &sub,
                        None,
                        (!had_webapp_keyboard).then_some("Редагування адреси скасовано."),
                        return_list_page,
                    )
                    .await?;
                    return Ok(true);
                }

                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_list_page,
                    None,
                    Some("Адресу не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(true);
            }

            let text = if was_canceled {
                "Налаштування скасовано."
            } else if had_broadcast {
                "Підготовку розсилки скасовано."
            } else {
                "Немає активного налаштування."
            };
            let _ = send_main_menu(state, ports, config, chat_id, text).await?;
            Ok(true)
        }
        "/status" => {
            send_status(state, ports, config, chat_id, user_id).await?;
            Ok(true)
        }
        "/manage" => {
            let wizard_mid = {
                let mut s = state.borrow_mut();
                s.data_api_legacy_manage_users.remove(&user_id);
                s.persistent
                    .setup_sessions
                    .get(&session_key)
                    .filter(|sess| sess.chat_id == chat_id)
                    .and_then(get_active_setup_callback_message_id)
            };
            let _ = navigate_to_manage_list(
                state, ports, config, chat_id, user_id, 0, wizard_mid, None,
            )
            .await?;
            Ok(true)
        }
        "/channels" => {
            let wizard_mid = {
                let mut s = state.borrow_mut();
                s.data_api_legacy_manage_users.insert(user_id, true);
                s.persistent
                    .setup_sessions
                    .get(&session_key)
                    .filter(|sess| sess.chat_id == chat_id)
                    .and_then(get_active_setup_callback_message_id)
            };
            let _ = navigate_to_manage_list(
                state,
                ports,
                config,
                chat_id,
                user_id,
                0,
                wizard_mid,
                Some(LOCAL_PUBLICATION_NOTICE),
            )
            .await?;
            Ok(true)
        }
        "/sync" => {
            let has_enabled = {
                let s = state.borrow();
                s.persistent
                    .subscriptions
                    .values()
                    .any(|x| x.owner_user_id == user_id && x.enabled)
            };
            if !has_enabled {
                let _ = send_private_text_safe(
                    state,
                    ports,
                    config,
                    chat_id,
                    "У вас немає підключень з увімкненим надсиланням графіків. Перевірте «Канали/групи».",
                    false,
                )
                .await?;
                return Ok(true);
            }
            let queued =
                queue_interactive_sync(state, ports, config, chat_id, user_id, None, false, "sync")
                    .await;
            send_interactive_sync_notice(state, ports, config, chat_id, &queued).await?;
            Ok(true)
        }
        "/help" => {
            send_help(state, ports, config, chat_id, user_id).await?;
            Ok(true)
        }
        "/menu_advanced_on" => {
            state.borrow_mut().set_advanced_menu_enabled(user_id, true);
            let _ =
                send_main_menu(state, ports, config, chat_id, "Розширене меню увімкнено.").await?;
            Ok(true)
        }
        "/menu_advanced_off" => {
            state.borrow_mut().set_advanced_menu_enabled(user_id, false);
            let _ =
                send_main_menu(state, ports, config, chat_id, "Спрощене меню увімкнено.").await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}
