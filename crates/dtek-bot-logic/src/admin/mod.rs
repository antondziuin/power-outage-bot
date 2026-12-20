//! Admin panel, delivery metrics & diagnostics inspector, design gallery,
//! bulk photo refresh jobs, active-user broadcast, and schedule audit/replay commands.
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs` (admin/broadcast sections),
//! `AdminLoading.cs`, `DeliveryMetrics.cs`, `DeliveryDiagnostics.cs`, `AdminDesigns.cs`,
//! `AdminPhotoJobs.cs`, `ScheduleReplay.cs`, and `ReplayLoading.cs`.

pub mod broadcast;
pub mod designs;
pub mod metrics;
pub mod panel;
pub mod photo_jobs;
pub mod replay;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use parking_lot::Mutex;
use tokio::task::JoinHandle;

use dtek_core::models::{ChannelSubscriptionState, TelegramApiResult};

use crate::error::BotResult;
use crate::parsing::{sanitize_for_telegram_html, try_parse_admin_callback_data};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, SendLane, SendTextRequest};
use crate::state::{BotRuntimeState, StateHandle};

pub use broadcast::{
    clear_pending_admin_broadcast, confirm_and_send_admin_broadcast, execute_admin_broadcast,
    get_admin_broadcast_recipient_user_ids, render_admin_broadcast_composer,
    render_admin_broadcast_confirmation, try_handle_pending_broadcast_input,
    AdminBroadcastConfirmView, AdminBroadcastSummary,
};
pub use designs::{
    admin_design_id, admin_design_rows, build_admin_design_sample_json, design_preset_label,
    normalize_design_id, queue_admin_design_sample, render_admin_design, render_admin_designs,
    send_admin_design_html, DesignPresetInfo, BUILTIN_DESIGN_PRESETS,
};
pub use metrics::{
    append_schedule_delivery_metrics_summary, delivery_reason_label, delivery_stage_label,
    delivery_status_label, format_delivery_duration, render_schedule_delivery_metrics,
    render_schedule_delivery_recipients,
};
pub use panel::{
    build_admin_audience_totals, build_admin_user_button_text, build_public_channel_links,
    cleanup_admin_chat_insights_cache, get_admin_user_summaries, get_subscriptions_by_owner,
    render_admin_user_addresses, render_admin_users_list, toggle_admin_user_subscription,
    AdminAudienceTotals, AdminSubscriptionToggle, AdminUserAddressesView, AdminUserSummary,
};
pub use photo_jobs::{
    capture_admin_photo_targets, is_admin_photo_current, queue_admin_photo_refresh,
    regenerate_admin_photos_snapshot, AdminPhotoDay, AdminPhotoRefreshSummary, AdminPhotoTarget,
};
pub use replay::{
    detect_replay_changes, export_replay_subscription_json, handle_schedule_audit_command,
    handle_schedule_backfill_cancel_command, handle_schedule_replay_command,
    handle_schedule_replay_list_command, parse_replay_json_payload, parse_replay_run_payload,
    parse_schedule_audit_args, parse_schedule_backfill_cancel_args, parse_schedule_replay_args,
    render_schedule_replay_subscriptions, replay_schedule_window, resolve_replay_address_stream_id,
    ReplayJsonPayload, ReplayRunPayload, ReplayWindow, ReplayWindowRequest, ScheduleAuditArgs,
    ScheduleBackfillCancelArgs, ScheduleReplayArgs,
};

pub const ADMIN_USERS_PAGE_SIZE: usize = 8;
pub const ADMIN_ADDRESSES_PAGE_SIZE: usize = 8;
pub const ADMIN_DESIGNS_PAGE_SIZE: usize = 6;
pub const ADMIN_USER_BUTTON_TEXT_MAX_LEN: usize = 42;
pub const ADMIN_BROADCAST_PREVIEW_MAX_LEN: usize = 1200;
pub const TELEGRAM_TEXT_SAFE_MAX_LEN: usize = 3900;
pub const ADMIN_CHAT_INSIGHTS_TTL_SECS: i64 = 15 * 60;
pub const ADMIN_CHAT_INSIGHTS_CLEANUP_INTERVAL_SECS: i64 = 5 * 60;
pub const ADMIN_CHAT_INSIGHTS_MAX_ENTRIES: usize = 2000;
pub const ADMIN_CHAT_INSIGHTS_FETCH_CONCURRENCY: usize = 8;
pub const ADMIN_BROADCAST_TIMEOUT_SECS: i64 = 30 * 60;

/// Shared borrowed runtime references passed into admin handlers and views.
#[derive(Clone, Copy)]
pub struct AdminContext<'a> {
    pub state: &'a Rc<RefCell<BotRuntimeState>>,
    pub admin: &'a Rc<RefCell<AdminRuntime>>,
    pub ports: &'a BotPorts,
    pub config: &'a BotRuntimeConfig,
}

/// Incoming `admin:*` inline callback payload and metadata.
#[derive(Debug, Clone, Copy)]
pub struct AdminCallbackRequest<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub callback_message_id: i32,
    pub callback_id: &'a str,
    pub callback_data: Option<&'a str>,
}

/// UI metadata paired with `BotRuntimeState::pending_admin_broadcasts`.
#[derive(Debug, Clone)]
pub struct AdminBroadcastMeta {
    pub chat_id: i64,
    pub return_users_page: i32,
    pub anchor_message_id: Option<i32>,
}

/// Auxiliary single-owner runtime state for admin views, job deduplication, and replay catalog cache.
#[derive(Default)]
pub struct AdminRuntime {
    pub broadcast_meta: HashMap<i64, AdminBroadcastMeta>,
    pub chat_types: HashMap<String, String>,
    pub audience_checked_at: HashMap<String, DateTime<Utc>>,
    pub next_insights_cleanup_utc: DateTime<Utc>,
    pub active_job_keys: Arc<Mutex<HashSet<String>>>,
    pub background_jobs: Vec<JoinHandle<()>>,
    pub replay_catalog_cache: Option<replay::ReplayCatalogCache>,
}

impl AdminRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn try_acquire_job_key(&self, key: &str) -> Option<JobKeyGuard> {
        let mut guard = self.active_job_keys.lock();
        if !guard.insert(key.to_string()) {
            return None;
        }
        Some(JobKeyGuard {
            keys: Arc::clone(&self.active_job_keys),
            key: key.to_string(),
        })
    }

    pub(crate) fn push_background_job(&mut self, handle: JoinHandle<()>) {
        self.background_jobs.retain(|h| !h.is_finished());
        self.background_jobs.push(handle);
    }

    /// Cancels all tracked admin background tasks on shutdown.
    pub fn abort_background_jobs(&mut self) {
        for handle in self.background_jobs.drain(..) {
            handle.abort();
        }
        self.active_job_keys.lock().clear();
    }
}

impl Drop for AdminRuntime {
    fn drop(&mut self) {
        self.abort_background_jobs();
    }
}

/// Awaits all currently tracked admin background jobs (useful for clean shutdown and deterministic tests).
pub async fn join_admin_background_jobs(admin: &Rc<RefCell<AdminRuntime>>) {
    let handles: Vec<JoinHandle<()>> = {
        let mut guard = admin.borrow_mut();
        std::mem::take(&mut guard.background_jobs)
    };
    for handle in handles {
        let _ = handle.await;
    }
}

pub(crate) struct JobKeyGuard {
    keys: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for JobKeyGuard {
    fn drop(&mut self) {
        self.keys.lock().remove(&self.key);
    }
}

/// High-level outcome of handling an `admin:*` inline callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminCallbackOutcome {
    /// Callback was fully handled inside the admin subsystem.
    Handled,
    /// Admin clicked "🏠 Головне меню" (`admin:menu:*`); caller should render main menu.
    ReturnToMainMenu {
        chat_id: i64,
        user_id: i64,
        callback_message_id: i32,
    },
    /// Caller was not an authorized admin; rejection toast was sent.
    Unauthorized,
    /// Callback data was not an `admin:*` action.
    NotAdminCallback,
}

/// Handles the `/admin` command. Enforces strict `config.is_admin(user_id)` authorization.
pub async fn handle_admin_command(
    ctx: AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
) -> BotResult<()> {
    if !ctx.config.is_admin(user_id) || chat_id != user_id {
        send_private_text_safe(ctx.ports, ctx.config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let notice = if clear_pending_admin_broadcast(ctx.state, ctx.admin, user_id) {
        Some("Підготовку розсилки скасовано.")
    } else {
        None
    };

    render_admin_users_list(ctx, chat_id, user_id, 0, None, notice).await
}

/// Dispatches an `admin:<action>:<payload>` inline callback with strict admin authorization.
pub async fn handle_admin_callback(
    ctx: AdminContext<'_>,
    state_handle: &StateHandle,
    req: AdminCallbackRequest<'_>,
) -> BotResult<AdminCallbackOutcome> {
    let state = ctx.state;
    let admin = ctx.admin;
    let ports = ctx.ports;
    let config = ctx.config;
    let AdminCallbackRequest {
        chat_id,
        user_id,
        callback_message_id,
        callback_id,
        callback_data,
    } = req;

    let Some((action, payload)) = try_parse_admin_callback_data(callback_data) else {
        return Ok(AdminCallbackOutcome::NotAdminCallback);
    };

    if !config.is_admin(user_id) || chat_id != user_id {
        answer_callback_safe(ports, config, callback_id, Some("Немає доступу.")).await;
        return Ok(AdminCallbackOutcome::Unauthorized);
    }

    let edit_message_id = (callback_message_id > 0).then_some(callback_message_id);

    match action.as_str() {
        "metrics" => {
            answer_callback_safe(ports, config, callback_id, None).await;
            render_schedule_delivery_metrics(
                state,
                ports,
                config,
                chat_id,
                user_id,
                &payload,
                edit_message_id,
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "md" => {
            answer_callback_safe(ports, config, callback_id, None).await;
            render_schedule_delivery_recipients(
                state,
                ports,
                config,
                chat_id,
                user_id,
                &payload,
                edit_message_id,
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "designs" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            render_admin_designs(ctx, chat_id, user_id, &payload, edit_message_id, None).await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "design" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            render_admin_design(ctx, chat_id, user_id, &payload, edit_message_id, None).await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "dimg" | "dhtml" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            let toast = if action == "dimg" {
                "Малюю приклад..."
            } else {
                "Готую файл..."
            };
            answer_callback_safe(ports, config, callback_id, Some(toast)).await;
            let notice = if action == "dimg" {
                queue_admin_design_sample(state, admin, ports, config, chat_id, user_id, &payload)
            } else {
                send_admin_design_html(state, ports, config, chat_id, user_id, &payload).await?
            };
            render_admin_design(
                ctx,
                chat_id,
                user_id,
                &payload,
                edit_message_id,
                notice.as_deref(),
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "users" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            let page = payload.trim().parse::<i32>().unwrap_or(0).max(0);
            answer_callback_safe(ports, config, callback_id, None).await;
            render_admin_users_list(ctx, chat_id, user_id, page, edit_message_id, None).await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "open" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            let Some((target_user_id, return_users_page)) =
                crate::parsing::try_parse_admin_open_payload(&payload)
            else {
                render_admin_users_list(
                    ctx,
                    chat_id,
                    user_id,
                    0,
                    edit_message_id,
                    Some("Не вдалося відкрити користувача."),
                )
                .await?;
                return Ok(AdminCallbackOutcome::Handled);
            };
            render_admin_user_addresses(
                ctx,
                AdminUserAddressesView {
                    chat_id,
                    user_id,
                    target_user_id,
                    requested_page_index: 0,
                    return_users_page,
                    edit_message_id,
                    notice: None,
                },
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "uaddrs" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            let Some((target_user_id, addresses_page, return_users_page)) =
                crate::parsing::try_parse_admin_addresses_payload(&payload)
            else {
                render_admin_users_list(
                    ctx,
                    chat_id,
                    user_id,
                    0,
                    edit_message_id,
                    Some("Невірні дані сторінки адрес."),
                )
                .await?;
                return Ok(AdminCallbackOutcome::Handled);
            };
            render_admin_user_addresses(
                ctx,
                AdminUserAddressesView {
                    chat_id,
                    user_id,
                    target_user_id,
                    requested_page_index: addresses_page,
                    return_users_page,
                    edit_message_id,
                    notice: None,
                },
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "utoggle" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            let Some((subscription_id, target_user_id, addresses_page, return_users_page)) =
                crate::parsing::try_parse_admin_user_toggle_payload(&payload)
            else {
                render_admin_users_list(
                    ctx,
                    chat_id,
                    user_id,
                    0,
                    edit_message_id,
                    Some("Невірні дані для перемикання підписки."),
                )
                .await?;
                return Ok(AdminCallbackOutcome::Handled);
            };
            toggle_admin_user_subscription(
                ctx,
                AdminSubscriptionToggle {
                    chat_id,
                    admin_user_id: user_id,
                    subscription_id: &subscription_id,
                    target_user_id,
                    addresses_page,
                    return_users_page,
                    edit_message_id,
                },
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "rsubs" | "rrefresh" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            let page = payload.trim().parse::<i32>().unwrap_or(0).max(0);
            render_schedule_replay_subscriptions(
                ctx,
                chat_id,
                user_id,
                page,
                edit_message_id,
                None,
                action == "rrefresh",
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "rrun" | "rc" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, Some("Запускаю replay...")).await;
            let Some(parsed) = parse_replay_run_payload(&payload) else {
                render_schedule_replay_subscriptions(
                    ctx,
                    chat_id,
                    user_id,
                    0,
                    edit_message_id,
                    Some("Невірні параметри replay."),
                    false,
                )
                .await?;
                return Ok(AdminCallbackOutcome::Handled);
            };
            let resolve_raw_alias = action == "rc";
            let queued =
                replay::queue_replay_window_job(ctx, chat_id, user_id, &parsed, resolve_raw_alias);
            let notice = if queued {
                "Replay додано до черги. Результат надійде окремим повідомленням."
            } else {
                "Для цього підключення й періоду Replay вже виконується або черга заповнена."
            };
            render_schedule_replay_subscriptions(
                ctx,
                chat_id,
                user_id,
                parsed.return_page,
                edit_message_id,
                Some(notice),
                false,
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "rjson" | "rjc" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, Some("Готую JSON...")).await;
            let Some(parsed) = parse_replay_json_payload(&payload) else {
                render_schedule_replay_subscriptions(
                    ctx,
                    chat_id,
                    user_id,
                    0,
                    edit_message_id,
                    Some("Невірні параметри JSON-експорту."),
                    false,
                )
                .await?;
                return Ok(AdminCallbackOutcome::Handled);
            };
            let resolve_raw_alias = action == "rjc";
            let queued = replay::queue_replay_json_export_job(
                ctx,
                chat_id,
                user_id,
                &parsed,
                resolve_raw_alias,
            );
            let notice = if queued {
                "JSON-експорт додано до черги. Результат надійде окремим повідомленням."
            } else {
                "Для цього підключення JSON-експорт вже виконується або черга заповнена."
            };
            render_schedule_replay_subscriptions(
                ctx,
                chat_id,
                user_id,
                parsed.return_page,
                edit_message_id,
                Some(notice),
                false,
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "bcast" => {
            let return_users_page = if payload.eq_ignore_ascii_case("compose") {
                0
            } else {
                payload.trim().parse::<i32>().unwrap_or(0).max(0)
            };
            answer_callback_safe(
                ports,
                config,
                callback_id,
                Some("Надішліть текст розсилки..."),
            )
            .await;
            broadcast::begin_admin_broadcast_session(
                state,
                admin,
                user_id,
                chat_id,
                return_users_page,
                edit_message_id,
            );
            render_admin_broadcast_composer(
                ctx,
                chat_id,
                user_id,
                return_users_page,
                edit_message_id,
                None,
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "bsend" => {
            let return_users_page = payload.trim().parse::<i32>().unwrap_or(0).max(0);
            confirm_and_send_admin_broadcast(ctx, state_handle, req, return_users_page).await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "bcancel" => {
            let return_users_page = payload.trim().parse::<i32>().unwrap_or(0).max(0);
            let had_pending = clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            let notice = if had_pending {
                "Підготовку розсилки скасовано."
            } else {
                "Немає активної підготовки розсилки."
            };
            render_admin_users_list(
                ctx,
                chat_id,
                user_id,
                return_users_page,
                edit_message_id,
                Some(notice),
            )
            .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "rephoto" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(
                ports,
                config,
                callback_id,
                Some("Запускаю оновлення картинок..."),
            )
            .await;
            let queued = queue_admin_photo_refresh(
                state,
                state_handle,
                admin,
                ports,
                config,
                chat_id,
                user_id,
            );
            let notice = if queued {
                "Оновлення картинок додано до черги. Результат надійде окремим повідомленням."
            } else {
                "Оновлення вже виконується або черга заповнена."
            };
            render_admin_users_list(ctx, chat_id, user_id, 0, edit_message_id, Some(notice))
                .await?;
            Ok(AdminCallbackOutcome::Handled)
        }
        "menu" => {
            clear_pending_admin_broadcast(state, admin, user_id);
            answer_callback_safe(ports, config, callback_id, None).await;
            Ok(AdminCallbackOutcome::ReturnToMainMenu {
                chat_id,
                user_id,
                callback_message_id,
            })
        }
        "noop" => {
            answer_callback_safe(ports, config, callback_id, None).await;
            Ok(AdminCallbackOutcome::Handled)
        }
        _ => {
            answer_callback_safe(ports, config, callback_id, Some("Невідома кнопка.")).await;
            Ok(AdminCallbackOutcome::Handled)
        }
    }
}

// ── Shared formatting & Telegram delivery helpers ────────────────────────────

pub(crate) async fn answer_callback_safe(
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

pub(crate) async fn send_private_text_safe(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<TelegramApiResult> {
    ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.to_string(),
                text: text.to_string(),
                lane: SendLane::Interactive,
                ..SendTextRequest::default()
            },
        )
        .await
}

pub(crate) async fn send_or_edit_inline_keyboard(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    edit_message_id: Option<i32>,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<TelegramApiResult> {
    if let Some(mid) = edit_message_id.filter(|&m| m > 0) {
        let edited = ports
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
        if edited.success || is_message_not_modified(&edited) {
            return Ok(edited);
        }
    }
    ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            rows,
            SendLane::Interactive,
        )
        .await
}

#[must_use]
pub(crate) fn is_message_not_modified(result: &TelegramApiResult) -> bool {
    result
        .error_text
        .as_deref()
        .is_some_and(|e| e.to_ascii_lowercase().contains("message is not modified"))
}

/// Truncates `value` to at most `max_chars` Unicode scalar values, appending `"..."` if trimmed.
#[must_use]
pub fn truncate_text_for_message(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let trimmed = value.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    if max_chars <= 3 {
        return trimmed.chars().take(max_chars).collect();
    }
    let prefix: String = trimmed.chars().take(max_chars - 3).collect();
    format!("{prefix}...")
}

/// HTML-escapes plain text for Telegram `parse_mode=HTML` and keeps it within `limit` characters
/// without splitting an HTML entity (`&amp;`, `&lt;`, `&gt;`).
#[must_use]
pub fn diagnostic_text(value: Option<&str>, limit: usize) -> String {
    let raw = truncate_text_for_message(value.unwrap_or(""), limit);
    let encoded = sanitize_for_telegram_html(&raw);
    truncate_diagnostic_text(&encoded, limit)
}

/// Truncates already-HTML-escaped text without splitting an `&...;` entity.
#[must_use]
pub fn truncate_diagnostic_text(encoded: &str, limit: usize) -> String {
    let chars: Vec<char> = encoded.chars().collect();
    if chars.len() <= limit {
        return encoded.to_string();
    }
    if limit <= 1 {
        return "…".to_string();
    }
    let mut len = limit - 1;
    if let Some(prefix_slice) = chars.get(..len) {
        if let Some(amp_idx) = prefix_slice.iter().rposition(|&c| c == '&') {
            if !chars
                .get(amp_idx..len)
                .is_some_and(|tail| tail.contains(&';'))
            {
                len = amp_idx;
            }
        }
    }
    let prefix: String = chars.iter().take(len).collect();
    format!("{prefix}…")
}

/// Formats an optional UTC timestamp in the configured timezone as `dd.MM.yyyy HH:mm:ss`, or `"невідомо"`.
#[must_use]
pub fn format_admin_timestamp(timestamp_utc: Option<DateTime<Utc>>, tz: Tz) -> String {
    let Some(ts) = timestamp_utc else {
        return "невідомо".to_string();
    };
    ts.with_timezone(&tz)
        .format("%d.%m.%Y %H:%M:%S")
        .to_string()
}

/// Formats forum topic display text (`"<name> (<id>)"` or `"<id>"`) if subscription targets a forum thread.
#[must_use]
pub(crate) fn format_topic_display_text(sub: &ChannelSubscriptionState) -> Option<String> {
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

/// Resolves subscription group text for admin UI display.
#[must_use]
pub(crate) fn resolve_subscription_group_text_for_ui(
    sub: &ChannelSubscriptionState,
    fallback: &str,
) -> String {
    if sub.is_all_groups_subscription {
        return crate::parsing::ALL_GROUPS_GROUP_TEXT.to_string();
    }
    if let Some(label) = sub
        .group_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return label.to_string();
    }
    if let Some(key) = sub
        .manual_group_key
        .as_deref()
        .or(sub.group_key.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return crate::outage_text::build_manual_group_label(key);
    }
    fallback.to_string()
}
