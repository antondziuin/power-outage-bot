//! Active-user broadcast composer, input capture, preview/confirmation,
//! cancellation, and sequential background delivery with delivery summary.
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs` (lines 10174–10303, 12376–12655)
//! and `AdminLoading.cs` (`SendAdminBroadcastSnapshotAsync`).

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::rc::Rc;

use chrono::{Duration, Utc};
use tracing::warn;

use dtek_core::models::BotPersistentState;

use crate::admin::{
    answer_callback_safe, diagnostic_text, render_admin_users_list, send_or_edit_inline_keyboard,
    send_private_text_safe, truncate_diagnostic_text, AdminBroadcastMeta, AdminRuntime,
    ADMIN_BROADCAST_PREVIEW_MAX_LEN, ADMIN_BROADCAST_TIMEOUT_SECS, TELEGRAM_TEXT_SAFE_MAX_LEN,
};
use crate::error::BotResult;
use crate::fingerprints::sha256_upper;
use crate::parsing::sanitize_for_telegram_html;
use crate::ports::{
    BotPorts, BotRuntimeConfig, InlineButton, SendLane, SendTextRequest, TelegramPort,
};
use crate::state::{
    is_blocked_user_telegram_failure, BotRuntimeState, PendingAdminBroadcastState, StateCommand,
    StateHandle,
};

/// Outcome counters produced by sequential background active-user broadcast.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminBroadcastSummary {
    pub total_recipients: usize,
    pub delivered: usize,
    pub blocked: usize,
    pub failed: usize,
    pub stopped_by_auth: bool,
}

impl AdminBroadcastSummary {
    #[must_use]
    pub fn format_message(&self) -> String {
        if self.total_recipients == 0 {
            return "Розсилку скасовано: немає користувачів з активними адресами.".to_string();
        }
        if self.stopped_by_auth {
            return format!(
                "Розсилку зупинено: доступ адміністратора або підключення бота змінилися. Доставлено {}/{}.",
                self.delivered, self.total_recipients
            );
        }
        let non_delivered = self.blocked + self.failed;
        if non_delivered == 0 {
            format!(
                "Розсилку завершено: доставлено {}/{}.",
                self.delivered, self.total_recipients
            )
        } else {
            format!(
                "Розсилку завершено: доставлено {}/{}, заблоковано: {}, помилок: {}.",
                self.delivered, self.total_recipients, self.blocked, self.failed
            )
        }
    }
}

/// Returns sorted, deduplicated user IDs of active, non-blocked subscription owners.
#[must_use]
pub fn get_admin_broadcast_recipient_user_ids(
    state: &BotPersistentState,
    telegram: &dyn TelegramPort,
    bot_token: &str,
) -> Vec<i64> {
    let mut recipients = BTreeSet::new();
    for sub in state.subscriptions.values() {
        if !sub.enabled || sub.owner_user_id <= 0 {
            continue;
        }
        let blocked_in_state = state
            .user_preferences
            .get(&sub.owner_user_id.to_string())
            .and_then(|p| p.telegram_blocked_at_utc)
            .is_some();
        if blocked_in_state || telegram.is_private_recipient_blocked(bot_token, sub.owner_user_id) {
            continue;
        }
        recipients.insert(sub.owner_user_id);
    }
    recipients.into_iter().collect()
}

fn prune_stale_broadcast_meta(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
) {
    let st = state.borrow();
    admin
        .borrow_mut()
        .broadcast_meta
        .retain(|uid, _| st.pending_admin_broadcasts.contains_key(uid));
}

/// Clears any pending broadcast draft/composer state for `user_id`.
pub fn clear_pending_admin_broadcast(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    user_id: i64,
) -> bool {
    if user_id == 0 {
        prune_stale_broadcast_meta(state, admin);
        return false;
    }
    let removed_state = state
        .borrow_mut()
        .pending_admin_broadcasts
        .remove(&user_id)
        .is_some();
    let _ = admin.borrow_mut().broadcast_meta.remove(&user_id);
    prune_stale_broadcast_meta(state, admin);
    removed_state
}

/// Starts a fresh broadcast composer session for `user_id`.
pub(crate) fn begin_admin_broadcast_session(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    user_id: i64,
    chat_id: i64,
    return_users_page: i32,
    anchor_message_id: Option<i32>,
) {
    if user_id == 0 {
        return;
    }
    prune_stale_broadcast_meta(state, admin);
    state.borrow_mut().pending_admin_broadcasts.insert(
        user_id,
        PendingAdminBroadcastState {
            awaiting_text: true,
            message_text: String::new(),
            created_at_utc: Utc::now(),
        },
    );
    admin.borrow_mut().broadcast_meta.insert(
        user_id,
        AdminBroadcastMeta {
            chat_id,
            return_users_page: return_users_page.max(0),
            anchor_message_id,
        },
    );
}

/// Parameters for rendering the admin broadcast preview & confirmation card.
#[derive(Debug, Clone, Copy)]
pub struct AdminBroadcastConfirmView<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub draft_text: &'a str,
    pub return_users_page: i32,
    pub anchor_message_id: Option<i32>,
    pub notice: Option<&'a str>,
}

/// Renders the admin broadcast composer card (`admin:bcast:*`).
pub async fn render_admin_broadcast_composer(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    return_users_page: i32,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
) -> BotResult<()> {
    let state = ctx.state;
    let ports = ctx.ports;
    let config = ctx.config;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let safe_page = return_users_page.max(0);
    let recipient_count = {
        let st = state.borrow();
        get_admin_broadcast_recipient_user_ids(
            &st.persistent,
            ports.telegram.as_ref(),
            &config.bot.bot_token,
        )
        .len()
    };

    let mut text = String::from("Адмінка: розсилка\n");
    if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(text, "{}", sanitize_for_telegram_html(n));
    }
    text.push('\n');
    let _ = writeln!(text, "Отримувачів (активна адреса): {recipient_count}");
    let _ = writeln!(text, "Сторінка повернення: {}", safe_page + 1);
    text.push('\n');
    text.push_str("Надішліть одним текстовим повідомленням те, що треба розіслати.\n");
    text.push_str("Після цього бот попросить підтвердження перед відправкою.\n");
    let _ = writeln!(text, "Максимум: {TELEGRAM_TEXT_SAFE_MAX_LEN} символів.");
    text.push_str("Щоб скасувати: /cancel або кнопка нижче.");

    let rows = vec![
        vec![InlineButton::callback(
            "❌ Скасувати розсилку",
            format!("admin:bcancel:{safe_page}"),
        )],
        vec![InlineButton::callback(
            "⬅️ До користувачів",
            format!("admin:users:{safe_page}"),
        )],
    ];

    let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
    let _ =
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows).await?;
    Ok(())
}

/// Renders the broadcast preview & confirmation card (`<= 1200` char preview).
pub async fn render_admin_broadcast_confirmation(
    ctx: crate::admin::AdminContext<'_>,
    view: AdminBroadcastConfirmView<'_>,
) -> BotResult<()> {
    let state = ctx.state;
    let ports = ctx.ports;
    let config = ctx.config;
    let AdminBroadcastConfirmView {
        chat_id,
        user_id,
        draft_text,
        return_users_page,
        anchor_message_id,
        notice,
    } = view;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let safe_page = return_users_page.max(0);
    let recipient_count = {
        let st = state.borrow();
        get_admin_broadcast_recipient_user_ids(
            &st.persistent,
            ports.telegram.as_ref(),
            &config.bot.bot_token,
        )
        .len()
    };

    let mut text = String::from("Адмінка: підтвердження розсилки\n");
    if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(text, "{}", sanitize_for_telegram_html(n));
    }
    text.push('\n');
    let _ = writeln!(text, "Отримувачів (активна адреса): {recipient_count}");
    text.push_str("Перевірте текст і підтвердіть відправку.\n\n");
    text.push_str("Текст повідомлення:\n------\n");
    text.push_str(&diagnostic_text(
        Some(draft_text),
        ADMIN_BROADCAST_PREVIEW_MAX_LEN,
    ));

    let rows = vec![
        vec![InlineButton::callback(
            "✅ Підтвердити відправку",
            format!("admin:bsend:{safe_page}"),
        )],
        vec![InlineButton::callback(
            "✏️ Змінити текст",
            format!("admin:bcast:{safe_page}"),
        )],
        vec![InlineButton::callback(
            "❌ Скасувати розсилку",
            format!("admin:bcancel:{safe_page}"),
        )],
        vec![InlineButton::callback(
            "⬅️ До користувачів",
            format!("admin:users:{safe_page}"),
        )],
    ];

    let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
    let _ = send_or_edit_inline_keyboard(ports, config, chat_id, anchor_message_id, &body, &rows)
        .await?;
    Ok(())
}

/// Captures free-text input while an admin has an active pending broadcast session.
pub async fn try_handle_pending_broadcast_input(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    text: &str,
) -> BotResult<bool> {
    prune_stale_broadcast_meta(state, admin);
    let pending_snapshot = {
        let st = state.borrow();
        let adm = admin.borrow();
        st.pending_admin_broadcasts.get(&user_id).cloned().map(|p| {
            let meta = adm
                .broadcast_meta
                .get(&user_id)
                .cloned()
                .unwrap_or(AdminBroadcastMeta {
                    chat_id,
                    return_users_page: 0,
                    anchor_message_id: None,
                });
            (p, meta)
        })
    };

    let Some((pending, meta)) = pending_snapshot else {
        return Ok(false);
    };

    if !config.is_admin(user_id) {
        clear_pending_admin_broadcast(state, admin, user_id);
        return Ok(false);
    }

    if !pending.awaiting_text {
        return Ok(false);
    }

    if meta.chat_id != 0 && meta.chat_id != chat_id {
        send_private_text_safe(
            ports,
            config,
            chat_id,
            "Розсилку очікуємо в іншому чаті. Відкрийте адмінку і запустіть сценарій ще раз.",
        )
        .await?;
        return Ok(true);
    }

    let ctx = crate::admin::AdminContext {
        state,
        admin,
        ports,
        config,
    };

    if Utc::now() - pending.created_at_utc > Duration::seconds(ADMIN_BROADCAST_TIMEOUT_SECS) {
        clear_pending_admin_broadcast(state, admin, user_id);
        render_admin_users_list(
            ctx,
            chat_id,
            user_id,
            meta.return_users_page,
            meta.anchor_message_id,
            Some("Підготовку розсилки скасовано: минув таймаут (30 хв)."),
        )
        .await?;
        return Ok(true);
    }

    let normalized = text.trim();
    if normalized.is_empty() {
        send_private_text_safe(
            ports,
            config,
            chat_id,
            "Текст порожній. Надішліть повідомлення для розсилки або /cancel.",
        )
        .await?;
        return Ok(true);
    }

    let char_count = normalized.chars().count();
    if char_count > TELEGRAM_TEXT_SAFE_MAX_LEN {
        let msg = format!(
            "Повідомлення занадто довге ({char_count} символів). Максимум {TELEGRAM_TEXT_SAFE_MAX_LEN}."
        );
        send_private_text_safe(ports, config, chat_id, &msg).await?;
        return Ok(true);
    }

    {
        let mut st = state.borrow_mut();
        st.pending_admin_broadcasts.insert(
            user_id,
            PendingAdminBroadcastState {
                awaiting_text: false,
                message_text: normalized.to_string(),
                created_at_utc: Utc::now(),
            },
        );
    }

    render_admin_broadcast_confirmation(
        ctx,
        AdminBroadcastConfirmView {
            chat_id,
            user_id,
            draft_text: normalized,
            return_users_page: meta.return_users_page,
            anchor_message_id: meta.anchor_message_id,
            notice: Some("Текст збережено. Підтвердіть відправку."),
        },
    )
    .await?;
    Ok(true)
}

/// Handles `admin:bsend:*`: validates pending broadcast, deduplicates by SHA-256 of draft,
/// spawns sequential background delivery on `SendLane::Background`, and updates the admin card.
pub async fn confirm_and_send_admin_broadcast(
    ctx: crate::admin::AdminContext<'_>,
    state_handle: &StateHandle,
    req: crate::admin::AdminCallbackRequest<'_>,
    return_users_page: i32,
) -> BotResult<()> {
    let state = ctx.state;
    let admin = ctx.admin;
    let ports = ctx.ports;
    let config = ctx.config;
    let chat_id = req.chat_id;
    let user_id = req.user_id;
    let edit_message_id = (req.callback_message_id > 0).then_some(req.callback_message_id);
    let callback_id = req.callback_id;
    if !config.is_admin(user_id) {
        answer_callback_safe(ports, config, callback_id, Some("Немає доступу.")).await;
        return Ok(());
    }

    let pending_snapshot = {
        let st = state.borrow();
        let adm = admin.borrow();
        st.pending_admin_broadcasts.get(&user_id).cloned().map(|p| {
            let meta = adm
                .broadcast_meta
                .get(&user_id)
                .cloned()
                .unwrap_or(AdminBroadcastMeta {
                    chat_id,
                    return_users_page: return_users_page.max(0),
                    anchor_message_id: edit_message_id,
                });
            (p, meta)
        })
    };

    let Some((pending, meta)) = pending_snapshot else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Немає підготовленої розсилки."),
        )
        .await;
        render_admin_users_list(
            ctx,
            chat_id,
            user_id,
            return_users_page.max(0),
            edit_message_id,
            Some("Немає підготовленої розсилки."),
        )
        .await?;
        return Ok(());
    };

    if meta.chat_id != 0 && meta.chat_id != chat_id {
        clear_pending_admin_broadcast(state, admin, user_id);
        answer_callback_safe(ports, config, callback_id, Some("Розсилку скасовано.")).await;
        render_admin_users_list(
            ctx,
            chat_id,
            user_id,
            meta.return_users_page,
            edit_message_id,
            Some("Розсилку скасовано: запущена з іншого чату."),
        )
        .await?;
        return Ok(());
    }

    if Utc::now() - pending.created_at_utc > Duration::seconds(ADMIN_BROADCAST_TIMEOUT_SECS) {
        clear_pending_admin_broadcast(state, admin, user_id);
        answer_callback_safe(ports, config, callback_id, Some("Сесію завершено.")).await;
        render_admin_users_list(
            ctx,
            chat_id,
            user_id,
            meta.return_users_page,
            edit_message_id,
            Some("Підготовку розсилки скасовано: минув таймаут (30 хв)."),
        )
        .await?;
        return Ok(());
    }

    let draft_text = pending.message_text.trim().to_string();
    if draft_text.is_empty() {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Спочатку надішліть текст."),
        )
        .await;
        render_admin_broadcast_composer(
            ctx,
            chat_id,
            user_id,
            meta.return_users_page,
            edit_message_id,
            Some("Текст розсилки відсутній. Надішліть його повідомленням."),
        )
        .await?;
        return Ok(());
    }

    answer_callback_safe(ports, config, callback_id, Some("Розсилаю...")).await;

    let recipients = {
        let st = state.borrow();
        get_admin_broadcast_recipient_user_ids(
            &st.persistent,
            ports.telegram.as_ref(),
            &config.bot.bot_token,
        )
    };

    let broadcast_key = format!("broadcast:{}", sha256_upper(draft_text.as_bytes()));
    let job_guard = admin.borrow().try_acquire_job_key(&broadcast_key);
    let queued = if let Some(guard) = job_guard {
        clear_pending_admin_broadcast(state, admin, user_id);
        let bg_ports = ports.clone();
        let bg_config = config.clone();
        let bg_handle = state_handle.clone();
        let handle = tokio::spawn(async move {
            let _guard = guard;
            let summary = execute_admin_broadcast(
                &bg_ports,
                &bg_config,
                &bg_handle,
                user_id,
                &recipients,
                &draft_text,
            )
            .await;
            let report = summary.format_message();
            let _ = send_private_text_safe(&bg_ports, &bg_config, chat_id, &report).await;
        });
        admin.borrow_mut().push_background_job(handle);
        true
    } else {
        false
    };

    let notice = if queued {
        "Розсилку додано до черги. Результат надійде окремим повідомленням."
    } else {
        "Така розсилка вже виконується або черга заповнена."
    };

    render_admin_users_list(
        ctx,
        chat_id,
        user_id,
        meta.return_users_page,
        edit_message_id,
        Some(notice),
    )
    .await
}

/// Sequentially delivers a broadcast text to `recipients` on `SendLane::Background`,
/// recording newly blocked recipients via `StateHandle` and returning delivery counters.
pub async fn execute_admin_broadcast(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    state_handle: &StateHandle,
    admin_user_id: i64,
    recipients: &[i64],
    message_text: &str,
) -> AdminBroadcastSummary {
    let mut summary = AdminBroadcastSummary {
        total_recipients: recipients.len(),
        ..AdminBroadcastSummary::default()
    };
    if recipients.is_empty() {
        return summary;
    }

    let escaped_text = truncate_diagnostic_text(
        &sanitize_for_telegram_html(message_text),
        TELEGRAM_TEXT_SAFE_MAX_LEN,
    );

    for &recipient_id in recipients {
        if !config.is_admin(admin_user_id) {
            summary.stopped_by_auth = true;
            return summary;
        }
        let recipient_chat = recipient_id.to_string();
        let send_res = ports
            .telegram
            .send_text(
                &config.bot.bot_token,
                SendTextRequest {
                    chat_id: recipient_chat.clone(),
                    text: escaped_text.clone(),
                    lane: SendLane::Background,
                    ..SendTextRequest::default()
                },
            )
            .await;

        match send_res {
            Ok(api_res) if api_res.success => {
                summary.delivered += 1;
            }
            Ok(api_res) => {
                if is_blocked_user_telegram_failure(
                    &recipient_chat,
                    api_res.status_code,
                    api_res.error_text.as_deref(),
                ) {
                    summary.blocked += 1;
                    let occurred_at_utc = Utc::now();
                    ports
                        .telegram
                        .restore_private_recipient_blocked(&config.bot.bot_token, recipient_id);
                    let _ = state_handle.post(StateCommand::ApplyBlockedTransition {
                        user_id: recipient_id,
                        blocked: true,
                        occurred_at_utc,
                        resume_publications: false,
                        reply: None,
                    });
                    if config.data_api_configured() {
                        if let Some(bot_id) = state_handle.bot_user_id().filter(|&id| id > 0) {
                            let transition = dtek_core::models::BotDataApiTelegramTransition {
                                bot_id,
                                telegram_user_id: recipient_id,
                                blocked: true,
                                occurred_at_utc,
                            };
                            let _ = ports
                                .data_api_store
                                .enqueue_status_transition(&config.state_db_path(), &transition)
                                .await;
                        }
                    }
                } else {
                    summary.failed += 1;
                    warn!(
                        recipient_user_id = recipient_id,
                        error = api_res.error_text.as_deref().unwrap_or("unknown"),
                        "Admin broadcast send failed"
                    );
                }
            }
            Err(err) => {
                summary.failed += 1;
                warn!(
                    recipient_user_id = recipient_id,
                    error = %err,
                    "Admin broadcast transport error"
                );
            }
        }
    }

    summary
}
