//! Main menu reply keyboard, settings navigation, setup session closure,
//! and retiring inline controls / WebApp launches.
//!
//! Ported from `Navigation.cs`, `ManageNavigation.cs`, `SettingsNavigation.cs`,
//! and `HostedService.cs` (`BuildMainMenuButtons`, `SendMainMenuAsync`),
//! without `WidgetsBeta` (ADR-004).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use chrono::Utc;

use crate::error::BotResult;
use crate::fsm::helpers::{
    is_delete_message_successful, retire_inline_controls, send_navigation_failure,
    send_or_edit_inline_keyboard, send_private_text_safe, try_handle_blocked_user,
};
use crate::fsm::manage::render_legacy_manage_list;
use crate::parsing::{
    MAIN_MENU_ADD_BUTTON, MAIN_MENU_ADMIN_BUTTON, MAIN_MENU_ADVANCED_OFF_BUTTON,
    MAIN_MENU_ASSISTANT_BUTTON, MAIN_MENU_CABINET_BUTTON, MAIN_MENU_GROUP_BUTTON,
    MAIN_MENU_HELP_BUTTON, MAIN_MENU_ISSUES_BUTTON, MAIN_MENU_MORE_BUTTON, MAIN_MENU_NEW_BUTTON,
    MAIN_MENU_SAVED_BUTTON, MAIN_MENU_SCHEDULES_BUTTON, MAIN_MENU_SCHEDULE_BUTTON,
    MAIN_MENU_STATUS_BUTTON,
};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, SendLane};
use crate::state::BotRuntimeState;

pub(super) fn schedule_count(state: &BotRuntimeState, user_id: i64) -> usize {
    state
        .persistent
        .subscriptions
        .values()
        .filter(|sub| sub.owner_user_id == user_id)
        .count()
}

pub(super) fn has_saved_addresses_screen(
    state: &BotRuntimeState,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> bool {
    ports.data_api.is_some()
        && crate::data_api::data_api_enabled(
            config,
            &crate::data_api::DataApiRoutingState::from_runtime(state, config),
        )
}

/// Telegram lays out two reply buttons per row. Keep the second row stable.
#[must_use]
pub fn build_main_menu_buttons(
    state: &BotRuntimeState,
    config: &BotRuntimeConfig,
    user_id: i64,
) -> Vec<String> {
    let first_row = match schedule_count(state, user_id) {
        0 => [MAIN_MENU_ADD_BUTTON, MAIN_MENU_GROUP_BUTTON],
        1 => [MAIN_MENU_SCHEDULE_BUTTON, MAIN_MENU_NEW_BUTTON],
        _ => [MAIN_MENU_SCHEDULES_BUTTON, MAIN_MENU_NEW_BUTTON],
    };
    let mut buttons: Vec<_> = first_row
        .into_iter()
        .chain([MAIN_MENU_ASSISTANT_BUTTON, MAIN_MENU_MORE_BUTTON])
        .map(str::to_owned)
        .collect();
    if !state.is_advanced_menu_enabled(user_id) {
        return buttons;
    }

    buttons.push(MAIN_MENU_STATUS_BUTTON.to_string());
    buttons.push(MAIN_MENU_CABINET_BUTTON.to_string());

    if config.is_admin(user_id) {
        buttons.push(MAIN_MENU_ADMIN_BUTTON.to_string());
    }

    buttons.push(MAIN_MENU_ADVANCED_OFF_BUTTON.to_string());
    buttons
}

/// Sends the main menu reply keyboard to `chat_id` (`HostedService.cs:13722-13769`).
pub async fn send_main_menu(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<bool> {
    let buttons = {
        let s = state.borrow();
        build_main_menu_buttons(&s, config, chat_id)
    };

    let result = ports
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

    if result.success {
        let mut s = state.borrow_mut();
        s.set_assistant_mode_enabled(chat_id, false);
        s.expanded_manage_settings.remove(&chat_id);
        let session_keys: Vec<String> = s
            .persistent
            .setup_sessions
            .iter()
            .filter(|(_, sess)| sess.chat_id == chat_id && sess.setup_web_app_keyboard_shown)
            .map(|(k, _)| k.clone())
            .collect();
        for key in session_keys {
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&key) {
                sess.setup_web_app_keyboard_shown = false;
                sess.setup_web_app_message_id = None;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        return Ok(true);
    }

    try_handle_blocked_user(state, chat_id, &result);
    send_navigation_failure(
        state,
        ports,
        config,
        chat_id,
        "Не вдалося відкрити меню. Спробуйте ще раз або надішліть /start.",
    )
    .await?;
    Ok(false)
}

/// Returns to the main menu, clearing assistant/broadcast/setup state, retiring active
/// post-appearance launches, and deleting or retiring `source_message_id` (`Navigation.cs:8-39`).
pub async fn return_to_main_menu(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    source_message_id: i32,
    text: &str,
) -> BotResult<bool> {
    if !send_main_menu(state, ports, config, chat_id, text).await? {
        return Ok(false);
    }

    {
        let mut s = state.borrow_mut();
        s.set_assistant_mode_enabled(user_id, false);
        s.pending_admin_broadcasts.remove(&user_id);
    }

    retire_post_appearance_launches(ports, config, user_id, 0).await?;
    close_setup_session(
        state,
        ports,
        config,
        chat_id,
        user_id,
        source_message_id,
        false,
    )
    .await?;

    if source_message_id > 0 {
        let del = ports
            .telegram
            .delete_message(
                &config.bot.bot_token,
                &chat_id.to_string(),
                source_message_id,
                SendLane::Interactive,
            )
            .await?;
        if !is_delete_message_successful(&del) {
            retire_inline_controls(ports, config, chat_id, source_message_id).await;
        }
    }

    Ok(true)
}

/// Offer ways to find a schedule. The existing wizard chooses the recipient later.
pub async fn navigate_to_add(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    edit_message_id: Option<i32>,
) -> BotResult<bool> {
    let mut rows = vec![
        vec![InlineButton::callback("🏠 За адресою", "manage:add:0")],
        vec![InlineButton::callback(
            MAIN_MENU_GROUP_BUTTON,
            "manage:known_group:0",
        )],
    ];
    if has_saved_addresses_screen(&state.borrow(), ports, config) {
        rows.push(vec![InlineButton::callback(
            MAIN_MENU_SAVED_BUTTON,
            "shared:list:0",
        )]);
    }
    rows.push(vec![InlineButton::callback(
        "🏠 Головне меню",
        "manage:menu:0",
    )]);
    let text = "➕ Додати графік\n\nЯк знайти графік? Потім оберете, куди його надсилати — сюди, у групу чи канал.";
    show_navigation_screen(
        state,
        ports,
        config,
        chat_id,
        user_id,
        edit_message_id,
        text,
        &rows,
    )
    .await
}

/// Secondary tools. Notification settings live on the selected schedule.
pub async fn navigate_to_settings(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    edit_message_id: Option<i32>,
) -> BotResult<bool> {
    let (has_issues, saved, advanced, count) = {
        let s = state.borrow();
        (
            s.persistent.subscriptions.values().any(|sub| {
                sub.owner_user_id == user_id && super::schedule_view::issue_for(sub).is_some()
            }),
            has_saved_addresses_screen(&s, ports, config),
            s.is_advanced_menu_enabled(user_id),
            schedule_count(&s, user_id),
        )
    };
    let mut rows = Vec::new();
    if has_issues {
        rows.push(vec![InlineButton::callback(
            MAIN_MENU_ISSUES_BUTTON,
            "manage:issues:0",
        )]);
    }
    if saved {
        rows.push(vec![InlineButton::callback(
            MAIN_MENU_SAVED_BUTTON,
            "shared:list:0",
        )]);
    }
    rows.push(vec![InlineButton::callback(
        MAIN_MENU_HELP_BUTTON,
        "manage:help:0",
    )]);
    rows.push(vec![if advanced {
        InlineButton::callback(MAIN_MENU_ADVANCED_OFF_BUTTON, "manage:advanced:off")
    } else {
        InlineButton::callback("🛠 Розширене меню", "manage:advanced:0")
    }]);
    rows.push(vec![InlineButton::callback(
        "🏠 Головне меню",
        "manage:menu:0",
    )]);
    let text = if count == 0 {
        "☰ Ще"
    } else {
        "☰ Ще\n\nЩоб змінити сповіщення, відкрийте графік і натисніть «⚙️ Налаштувати»."
    };
    show_navigation_screen(
        state,
        ports,
        config,
        chat_id,
        user_id,
        edit_message_id,
        text,
        &rows,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Common Telegram navigation parameters"
)]
pub(super) async fn show_navigation_screen(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    edit_message_id: Option<i32>,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<bool> {
    let delivered =
        send_or_edit_inline_keyboard(state, ports, config, chat_id, edit_message_id, text, rows)
            .await?;
    if delivered {
        finish_navigation(state, ports, config, chat_id, user_id, edit_message_id).await?;
    }
    Ok(delivered)
}

// Only retire the old wizard after the destination was successfully displayed.
async fn finish_navigation(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    edit_message_id: Option<i32>,
) -> BotResult<()> {
    state.borrow_mut().expanded_manage_settings.remove(&user_id);
    let keep_id = edit_message_id.unwrap_or(0);
    retire_post_appearance_launches(ports, config, user_id, keep_id).await?;
    close_setup_session(state, ports, config, chat_id, user_id, keep_id, false).await
}

/// Navigates to the manage subscriptions list, closing any open setup session on delivery
/// (`ManageNavigation.cs:7-29`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM navigation signature"
)]
pub async fn navigate_to_manage_list(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    page: i32,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
) -> BotResult<bool> {
    let use_shared_list = {
        let s = state.borrow();
        let legacy_only = s
            .data_api_legacy_manage_users
            .get(&user_id)
            .copied()
            .unwrap_or(false);
        !legacy_only && has_saved_addresses_screen(&s, ports, config)
    };
    let delivered = if use_shared_list {
        let ui_state = state.borrow().shared_manage_ui();
        crate::data_api::render_shared_addresses_list(
            state,
            &ui_state,
            ports,
            config,
            &crate::data_api::SharedListRequest {
                chat_id,
                user_id,
                requested_page: page,
                edit_message_id,
                notice,
                now_utc: Utc::now(),
            },
        )
        .await?
    } else {
        render_legacy_manage_list(
            state,
            ports,
            config,
            chat_id,
            user_id,
            page,
            edit_message_id,
            notice,
        )
        .await?
    };
    if delivered {
        finish_navigation(state, ports, config, chat_id, user_id, edit_message_id).await?;
    }
    Ok(delivered)
}

/// Closes any active setup session in `chat_id` for `user_id`, retiring its inline controls
/// and deleting its setup WebApp prompt (`Navigation.cs:41-68`).
pub async fn close_setup_session(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    keep_message_id: i32,
    preserve_reply_keyboard: bool,
) -> BotResult<()> {
    let removed = {
        let mut s = state.borrow_mut();
        let key = user_id.to_string();
        if s.persistent
            .setup_sessions
            .get(&key)
            .is_some_and(|sess| sess.chat_id == chat_id)
        {
            let sess = s.persistent.setup_sessions.remove(&key);
            s.state_dirty = true;
            sess
        } else {
            None
        }
    };

    let Some(session) = removed else {
        return Ok(());
    };

    if session.setup_web_app_keyboard_shown && !preserve_reply_keyboard {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            chat_id,
            "Налаштування закрито. Оберіть дію в картці вище.",
            true,
        )
        .await?;
    }

    let web_app_mid = session.setup_web_app_message_id;
    if let Some(mid) = web_app_mid.filter(|&id| id > 0 && id != keep_message_id) {
        let del = ports
            .telegram
            .delete_message(
                &config.bot.bot_token,
                &session.chat_id.to_string(),
                mid,
                SendLane::Interactive,
            )
            .await?;
        if !is_delete_message_successful(&del) {
            retire_inline_controls(ports, config, session.chat_id, mid).await;
        }
    }

    let mut retired = HashSet::new();
    for mid in [
        session.setup_wizard_message_id,
        session.house_keyboard_message_id,
        session.await_channel_message_id,
    ]
    .into_iter()
    .flatten()
    {
        if mid > 0 && mid != keep_message_id && Some(mid) != web_app_mid && retired.insert(mid) {
            retire_inline_controls(ports, config, chat_id, mid).await;
        }
    }

    Ok(())
}

/// Deletes (or retires inline controls on) the active setup session's WebApp prompt message
/// (`Navigation.cs:70-87`).
pub async fn delete_setup_webapp_prompt(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    keep_message_id: i32,
) -> BotResult<()> {
    let target = {
        let mut s = state.borrow_mut();
        let key = user_id.to_string();
        if let Some(sess) = s.persistent.setup_sessions.get_mut(&key) {
            let pair = (sess.chat_id, sess.setup_web_app_message_id);
            sess.setup_web_app_message_id = None;
            sess.updated_at_utc = Utc::now();
            s.state_dirty = true;
            Some(pair)
        } else {
            None
        }
    };

    if let Some((chat_id, Some(mid))) = target {
        if mid > 0 && mid != keep_message_id {
            let del = ports
                .telegram
                .delete_message(
                    &config.bot.bot_token,
                    &chat_id.to_string(),
                    mid,
                    SendLane::Interactive,
                )
                .await?;
            if !is_delete_message_successful(&del) {
                retire_inline_controls(ports, config, chat_id, mid).await;
            }
        }
    }
    Ok(())
}

/// Cancels all open post-appearance WebApp launches for `user_id` and retires their inline controls
/// (`WebAppSubmissions.cs:346-353`).
pub async fn retire_post_appearance_launches(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    keep_message_id: i32,
) -> BotResult<()> {
    let db_path = config.state_db_path();
    let retired_ids = ports
        .ops_store
        .cancel_owner_post_appearance_launches(&db_path, user_id)
        .await?;
    for mid in retired_ids {
        if mid > 0 && mid != keep_message_id {
            retire_inline_controls(ports, config, user_id, mid).await;
        }
    }
    Ok(())
}

/// Explains why a group-only WebApp selection cannot be used while editing an address
/// (`ManageNavigation.cs:31-38`).
pub async fn explain_group_only_selection_during_address_edit(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
) -> BotResult<()> {
    send_navigation_failure(
        state,
        ports,
        config,
        chat_id,
        "Зміна адреси ще не завершена. Відкрийте форму знову та оберіть режим «Повна адреса». \
Щоб додати окремий графік лише за групою, спочатку скасуйте зміну адреси та скористайтеся /setup.",
    )
    .await
}
