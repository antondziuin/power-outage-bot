//! Durable interactive sync queue enqueue & worker tick (`InteractiveSync.cs` + `TemplateEditor.cs`).

use chrono::{DateTime, Utc};

use dtek_core::models::ChannelSubscriptionState;
use dtek_core::regions::source_id_for_region;

use crate::error::BotResult;
use crate::parsing::{
    build_manage_target_payload, sanitize_for_telegram_html, ALL_GROUPS_GROUP_TEXT,
};
use crate::ports::{
    BotPorts, BotRuntimeConfig, InlineButton, InteractiveSyncEnqueueOutcome, InteractiveSyncJob,
    SendLane, SendTextRequest,
};
use crate::publication::flow::{
    format_group_value_for_ui, interactive_sync_target, is_expired_publication_day,
    resolve_subscription_group_text_for_ui,
};
use crate::publication::publish::{
    apply_blocked_user_transition, regenerate_subscription_day_photos, ChatCooldownTracker,
    PublishContext,
};
use crate::publication::source_sync::{
    reconcile_missing_subscription_chats, sync_subscription_batch,
};
use crate::state::{is_blocked_user_telegram_failure, StateHandle};

/// Interactive sync kind for template-editor apply with post redraw & reply.
pub const TEMPLATE_EDITOR_SYNC_KIND: &str = "template";
/// Interactive sync kind for template-editor quiet in-place photo redraw (no chat replies).
pub const TEMPLATE_EDITOR_QUIET_REFRESH_KIND: &str = "template_quiet";
/// Maximum transient retries (`job.attempts < 2` -> up to 2 retries / 3 total attempts).
pub const INTERACTIVE_SYNC_MAX_RETRIES: i32 = 2;

/// Request parameters for enqueueing a durable interactive sync job (`InteractiveSync.cs:32-73`).
#[derive(Debug, Clone, Copy)]
pub struct InteractiveSyncRequest<'a> {
    pub reply_chat_id: i64,
    pub owner_user_id: i64,
    pub subscription_id: Option<&'a str>,
    pub initial_publication: bool,
    pub kind: &'a str,
    pub previous_group_key: Option<&'a str>,
}

/// Enqueues a durable interactive sync job (`InteractiveSync.cs:32-73`).
///
/// Deduplicates by `owner:{id}` or `subscription:{id}:{fp}` (with `:template_quiet` suffix for
/// quiet refreshes) and returns the exact Ukrainian status message to show the user.
pub async fn queue_interactive_sync(
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    request: &InteractiveSyncRequest<'_>,
) -> BotResult<String> {
    let InteractiveSyncRequest {
        reply_chat_id,
        owner_user_id,
        subscription_id,
        initial_publication,
        kind,
        previous_group_key,
    } = *request;
    if owner_user_id <= 0 || reply_chat_id != owner_user_id {
        return Ok("Запустіть перевірку у власному приватному чаті з ботом.".to_string());
    }

    let mut fingerprint: Option<String> = None;
    if let Some(sub_id) = subscription_id {
        let snap = state.snapshot();
        let Some(sub) = snap.subscriptions.get(sub_id) else {
            return Ok("Підписку змінено або видалено. Оновіть список адрес.".to_string());
        };
        if sub.owner_user_id != owner_user_id {
            return Ok("Підписку змінено або видалено. Оновіть список адрес.".to_string());
        }
        if !sub.enabled {
            return Ok(
                "Надсилання в цей чат призупинено. Увімкніть його в налаштуваннях, щоб отримати графік."
                    .to_string(),
            );
        }
        fingerprint = Some(interactive_sync_target(sub));
    }

    let mut dedup_key = match subscription_id {
        None => format!("owner:{owner_user_id}"),
        Some(sub_id) => format!(
            "subscription:{sub_id}:{}",
            fingerprint.as_deref().unwrap_or("")
        ),
    };
    if kind == TEMPLATE_EDITOR_QUIET_REFRESH_KIND {
        dedup_key.push(':');
        dedup_key.push_str(kind);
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
        previous_group_key: previous_group_key.map(str::to_string),
        attempts: 0,
    };

    let db_path = config.state_db_path();
    let msg = match ports
        .ops_store
        .enqueue_interactive_sync(&db_path, &job)
        .await
    {
        Ok(InteractiveSyncEnqueueOutcome::Added) => {
            "Перевірку додано до черги. Повідомлю результат."
        }
        Ok(InteractiveSyncEnqueueOutcome::AlreadyQueued) => {
            "Перевірка вже в черзі або виконується."
        }
        Ok(InteractiveSyncEnqueueOutcome::QueueFull) => {
            "Черга перевірок заповнена. Спробуйте за хвилину."
        }
        Err(_) => "Не вдалося зберегти запит перевірки. Спробуйте ще раз за хвилину.",
    };
    Ok(msg.to_string())
}

/// Claims and executes one durable interactive sync job (`InteractiveSync.cs:116-175`).
///
/// Returns `Ok(true)` if a job was claimed and processed (or re-queued on transient error),
/// or `Ok(false)` when the queue is empty or the bot is disabled.
pub async fn run_interactive_sync_tick(
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    cooldowns: &ChatCooldownTracker,
    now_utc: DateTime<Utc>,
) -> BotResult<bool> {
    if !config.bot.enabled || config.bot.bot_token.trim().is_empty() {
        return Ok(false);
    }

    let db_path = config.state_db_path();
    let Some(job) = ports.ops_store.claim_interactive_sync(&db_path).await? else {
        return Ok(false);
    };

    let ctx = PublishContext::new(
        ports,
        state,
        config,
        cooldowns,
        SendLane::Interactive,
        now_utc,
    );

    if job.kind == TEMPLATE_EDITOR_QUIET_REFRESH_KIND {
        let mut should_retry = false;
        if let Some(mut sub) = current_interactive_target(&ctx, &job) {
            let _publish_guard = state
                .lock_subscription_publish(&sub.subscription_id)
                .await;
            if let Some(fresh) = state.latest_subscription_for_publish(&sub.subscription_id) {
                if fresh.enabled {
                    sub = fresh;
                }
            }
            let tz = config.time_zone();
            match regenerate_subscription_day_photos(&ctx, &mut sub, None, None, None, tz, true)
                .await
            {
                Ok(counts) => {
                    let incomplete =
                        counts.failed > 0 || (counts.updated == 0 && counts.skipped > 0);
                    if incomplete {
                        should_retry = job.attempts < INTERACTIVE_SYNC_MAX_RETRIES;
                    }
                }
                Err(_) => {
                    should_retry = job.attempts < INTERACTIVE_SYNC_MAX_RETRIES;
                }
            }
        }
        ports
            .ops_store
            .finish_interactive_sync(&db_path, &job, should_retry)
            .await?;
        return Ok(true);
    }

    if !is_interactive_target_current(&ctx, &job) {
        ports
            .ops_store
            .finish_interactive_sync(&db_path, &job, false)
            .await?;
        return Ok(true);
    }

    let exec_result = execute_interactive_sync_job(&ctx, &job).await;
    match exec_result {
        Ok(synced_subscription) => {
            // Release the SQLite running=1 lease before sending the Telegram notice so a
            // transport failure or cancellation can never permanently wedge this dedup key.
            ports
                .ops_store
                .finish_interactive_sync(&db_path, &job, false)
                .await?;
            if is_interactive_target_current(&ctx, &job) {
                let reply_text =
                    build_interactive_sync_result_text(&ctx, &job, synced_subscription.as_ref());
                let rows = completion_buttons(&job, synced_subscription.as_ref());
                send_interactive_sync_notice(&ctx, job.reply_chat_id, &reply_text, &rows).await?;
            }
        }
        Err(_) => {
            let retry = job.attempts < INTERACTIVE_SYNC_MAX_RETRIES;
            ports
                .ops_store
                .finish_interactive_sync(&db_path, &job, retry)
                .await?;
            if !retry && job.kind != TEMPLATE_EDITOR_QUIET_REFRESH_KIND {
                send_interactive_sync_notice(
                    &ctx,
                    job.reply_chat_id,
                    "Не вдалося завершити перевірку. Спробуйте пізніше.",
                    &[],
                )
                .await?;
            }
        }
    }

    Ok(true)
}

async fn execute_interactive_sync_job(
    ctx: &PublishContext<'_>,
    job: &InteractiveSyncJob,
) -> BotResult<Option<ChannelSubscriptionState>> {
    reconcile_missing_subscription_chats(ctx).await?;
    let enabled = ctx.state.enabled_subscriptions_snapshot();
    let selected: Vec<ChannelSubscriptionState> = enabled
        .iter()
        .filter(|s| s.owner_user_id == job.owner_user_id)
        .filter(|s| {
            job.subscription_id
                .as_deref()
                .is_none_or(|id| s.subscription_id.eq_ignore_ascii_case(id))
        })
        .cloned()
        .collect();

    let report = sync_subscription_batch(
        ctx,
        &selected,
        &enabled,
        job.initial_publication,
        ctx.config.data_api_configured(),
    )
    .await?;

    if report.failed > 0 && report.processed == 0 {
        return Err(crate::error::BotLogicError::Collector(
            "Interactive sync failed for every requested subscription.".into(),
        ));
    }

    let updated_sub = job
        .subscription_id
        .as_deref()
        .and_then(|id| ctx.state.latest_subscription_for_publish(id));
    Ok(updated_sub)
}

fn is_interactive_target_current(ctx: &PublishContext<'_>, job: &InteractiveSyncJob) -> bool {
    if job.owner_user_id <= 0 || job.reply_chat_id != job.owner_user_id {
        return false;
    }
    if ctx
        .ports
        .telegram
        .is_private_recipient_blocked(&ctx.config.bot.bot_token, job.owner_user_id)
    {
        return false;
    }
    let snap = ctx.state.snapshot();
    if snap
        .user_preferences
        .get(&job.owner_user_id.to_string())
        .and_then(|p| p.telegram_blocked_at_utc)
        .is_some()
    {
        return false;
    }
    let Some(sub_id) = job.subscription_id.as_deref() else {
        return true;
    };
    snap.subscriptions.get(sub_id).is_some_and(|sub| {
        sub.owner_user_id == job.owner_user_id
            && sub.enabled
            && job
                .target_fingerprint
                .as_deref()
                .is_none_or(|fp| interactive_sync_target(sub) == fp)
    })
}

fn current_interactive_target(
    ctx: &PublishContext<'_>,
    job: &InteractiveSyncJob,
) -> Option<ChannelSubscriptionState> {
    if !is_interactive_target_current(ctx, job) {
        return None;
    }
    let sub_id = job.subscription_id.as_deref()?;
    ctx.state.snapshot().subscriptions.get(sub_id).cloned()
}

/// Formats the Ukrainian completion reply for `manual`, `initial`, `group_auto`, and `template`
/// interactive sync jobs (`InteractiveSync.cs:177-222`).
#[must_use]
pub fn build_interactive_sync_result_text(
    ctx: &PublishContext<'_>,
    job: &InteractiveSyncJob,
    subscription: Option<&ChannelSubscriptionState>,
) -> String {
    let tz = ctx.config.time_zone();
    let mut text = if let (Some(sub), "group_auto") = (subscription, job.kind.as_str()) {
        let group = resolve_subscription_group_text_for_ui(sub, "ще не підтверджена");
        let previous = format_group_value_for_ui(job.previous_group_key.as_deref(), "невідома");
        let uses_api =
            ctx.config.data_api_configured() && source_id_for_region(&sub.region_id).is_some();
        let group_confirmed = !uses_api
            || (!sub.line_selection_needs_confirmation
                && sub.last_confirmed_group_key == sub.group_key);

        let mut msg = if group_confirmed {
            format!("Автовизначення увімкнено. Група: {previous} → {group}.")
        } else {
            format!("Автовизначення увімкнено. Актуальна група ще не підтверджена; остання відома: {group}.")
        };

        let graph_updated = group_confirmed
            && sub.last_sync_error.is_none()
            && sub.day_messages.values().any(|day| {
                !is_expired_publication_day(day.day_epoch, tz, ctx.now_utc)
                    && (day.message_id > 0
                        || day
                            .advance_no_outages_notification_hash
                            .as_deref()
                            .is_some_and(|h| !h.trim().is_empty()))
                    && sub.group_key.as_deref() == Some(day.published_group_key.as_str())
                    && day
                        .pending_publish_operation_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
            });
        if graph_updated {
            msg.push_str("\nГрафік оновлено.");
        } else {
            msg.push_str("\nОновлення графіка ще не підтверджене. Перевіримо автоматично.");
        }
        msg
    } else if let (Some(sub), "initial") = (subscription, job.kind.as_str()) {
        let group = if sub.is_all_groups_subscription {
            ALL_GROUPS_GROUP_TEXT.to_string()
        } else {
            resolve_subscription_group_text_for_ui(sub, "Групу ще не підтверджено")
        };
        let address = crate::publication::flow::owner_location(sub);
        let mut msg = "✅ Налаштування завершено!".to_string();
        if !address.is_empty() {
            msg.push_str(&format!("\n📍 {address}"));
        }
        if !address.ends_with(&group) {
            msg.push_str(&format!("\n🔌 {group}"));
        }
        if !sub.channel_display_name.trim().is_empty() {
            msg.push_str(&format!("\n💬 {}", sub.channel_display_name));
        }
        if sub.is_group_only() {
            msg.push_str("\nБез адреси бот не відстежує зміну групи будинку.");
        }
        msg
    } else if job.kind == TEMPLATE_EDITOR_SYNC_KIND {
        if subscription.is_none_or(|s| s.last_sync_error.is_none()) {
            "🎨 Новий вигляд поста застосовано. Останні пости в чаті оновлено.".to_string()
        } else {
            "🎨 Новий вигляд поста збережено. Пости оновляться після наступної успішної перевірки."
                .to_string()
        }
    } else {
        "Перевірку графіків завершено.".to_string()
    };

    let has_failed = match subscription {
        Some(sub) => sub.last_sync_error.is_some(),
        None => ctx.state.snapshot().subscriptions.values().any(|s| {
            s.owner_user_id == job.owner_user_id && s.enabled && s.last_sync_error.is_some()
        }),
    };
    if has_failed {
        text.push_str("\n⏳ Частина даних недоступна. Перевіримо автоматично.");
    }
    text
}

// The first schedule photos can push the setup card several screens up the chat.
fn completion_buttons(
    job: &InteractiveSyncJob,
    subscription: Option<&ChannelSubscriptionState>,
) -> Vec<Vec<InlineButton>> {
    let Some(sub) = subscription else {
        return Vec::new();
    };
    if job.kind != "initial"
        || job.reply_chat_id != job.owner_user_id
        || job.owner_user_id <= 0
        || sub.owner_user_id != job.owner_user_id
        || job.subscription_id.as_deref() != Some(sub.subscription_id.as_str())
        || sub.subscription_id.trim().is_empty()
    {
        return Vec::new();
    }
    let target = build_manage_target_payload(&sub.subscription_id, 0);
    vec![vec![
        InlineButton::callback("📅 Графік", format!("manage:schedule:{target}")),
        InlineButton::callback("⚙️ Налаштувати", format!("manage:open:{target}")),
    ]]
}

async fn send_interactive_sync_notice(
    ctx: &PublishContext<'_>,
    chat_id: i64,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<()> {
    let chat_str = chat_id.to_string();
    let text = sanitize_for_telegram_html(text);
    let token = &ctx.config.bot.bot_token;
    let telegram = &ctx.ports.telegram;
    let res = if rows.is_empty() {
        telegram
            .send_text(
                token,
                SendTextRequest {
                    chat_id: chat_str.clone(),
                    text,
                    lane: SendLane::Interactive,
                    remove_reply_keyboard: false,
                    reply_to_message_id: None,
                    message_thread_id: None,
                    disable_notification: false,
                },
            )
            .await?
    } else {
        telegram
            .send_inline_keyboard(token, chat_id, &text, rows, SendLane::Interactive)
            .await?
    };
    if !res.success
        && is_blocked_user_telegram_failure(&chat_str, res.status_code, res.error_text.as_deref())
    {
        apply_blocked_user_transition(ctx, chat_id).await?;
    }
    Ok(())
}
