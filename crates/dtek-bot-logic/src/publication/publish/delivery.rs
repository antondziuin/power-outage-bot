use super::composition::TEXT_FALLBACK_FRAME;
use super::decision::withdrawn_day_key;
use super::PublishContext;
use crate::error::{BotLogicError, BotResult};
use crate::outage_text::is_no_outages_notice_content_hash;
use crate::parsing::sanitize_for_telegram_html;
use crate::ports::{EditPhotoMediaRequest, SendPhotoRequest, SendTextRequest};
use crate::publication::flow::{
    data_api_address_matches, is_data_api_personal_address, is_delete_message_result_successful,
    is_message_not_modified, is_rate_limited, PublishResult,
};
use crate::state::{
    is_blocked_user_telegram_failure, telegram_publication_pause_reason, StateCommand,
    MISSING_TELEGRAM_CHAT_PAUSE_ERROR,
};
use chrono::Duration;
use chrono_tz::Tz;
use dtek_core::models::{
    BotDataApiTelegramTransition, ChannelSubscriptionState, TelegramApiResult,
};
use dtek_core::schedule::PublishDeduplicationHelper;
use serde_json::Value;

/// The same pre-send check, deduplication key, and post-send receipt apply to
/// both media and the human-readable schedule used when the renderer fails.
pub(super) async fn send_schedule(
    ctx: &PublishContext<'_>,
    request: SendPhotoRequest,
    text_fallback: bool,
    can_send: &(dyn Fn() -> bool + Send + Sync),
) -> BotResult<TelegramApiResult> {
    if text_fallback {
        crate::publication::health::record_text_fallback();
        let text = SendTextRequest {
            chat_id: request.chat_id,
            text: request.caption,
            lane: request.lane,
            remove_reply_keyboard: false,
            message_thread_id: request.message_thread_id,
            disable_notification: request.disable_notification,
            reply_to_message_id: request.reply_to_message_id,
        };
        ctx.ports
            .telegram
            .send_publication_text(&ctx.config.bot.bot_token, text, can_send)
            .await
    } else {
        ctx.ports
            .telegram
            .send_publication_photo(&ctx.config.bot.bot_token, request, can_send)
            .await
    }
}

pub(super) fn is_superseded_response(res: &TelegramApiResult) -> bool {
    res.status_code == Some(409) && res.error_text.as_deref() == Some("publication_superseded")
}

/// Checks whether a subscription still exists and passes optional Data API owner/address access checks.
pub async fn can_deliver_publication(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    expected_fingerprint: &str,
    expected_user_revision: i64,
    use_data_api_access_check: bool,
) -> BotResult<bool> {
    if !ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        expected_fingerprint,
        expected_user_revision,
    ) {
        return Ok(false);
    }

    if use_data_api_access_check && ctx.config.data_api_configured() {
        if let Some(api) = &ctx.ports.data_api {
            let allowed = check_data_api_publication_access(ctx, api.as_ref(), subscription).await;
            if !allowed {
                return Ok(false);
            }
        }
    }

    Ok(ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        expected_fingerprint,
        expected_user_revision,
    ))
}

async fn check_data_api_publication_access(
    ctx: &PublishContext<'_>,
    api: &dyn crate::ports::DataApiPort,
    sub: &ChannelSubscriptionState,
) -> bool {
    let routing = ctx.state.data_api_routing(ctx.config);
    if !crate::data_api::is_data_api_publication_active(ctx.config, &routing, sub, ctx.now_utc) {
        return true;
    }
    let db_path = ctx.config.state_db_path();
    let bot_id = routing.bot_id;
    if is_data_api_personal_address(sub) {
        let fallback_bindings = if routing.saved_bindings.is_empty() {
            Some(
                ctx.ports
                    .data_api_store
                    .get_bindings(&db_path, bot_id)
                    .await
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        let bindings = fallback_bindings
            .as_ref()
            .unwrap_or(&routing.saved_bindings);
        let Some(binding) = bindings.get(&sub.subscription_id) else {
            return false;
        };
        if binding.bot_id != bot_id || binding.telegram_user_id != sub.owner_user_id {
            return false;
        }
        match api
            .get_subscription(sub.owner_user_id, binding.user_subscription_id)
            .await
        {
            Ok(addr) => {
                addr.enabled && addr.monitoring_active && data_api_address_matches(sub, &addr)
            }
            Err(_) => false,
        }
    } else {
        match api.get_user(sub.owner_user_id).await {
            Ok(owner) => {
                owner.enabled
                    && owner
                        .telegram_blocked_at
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
            }
            Err(BotLogicError::DataApi {
                status_code: Some(404),
                ..
            }) => true,
            Err(_) => false,
        }
    }
}

/// Handles 403 blocked-user and 400/403 missing-chat Telegram failures via `StateCommand`s.
///
/// Returns `true` when the error was handled as a blocked user or missing chat.
pub async fn handle_telegram_chat_failure(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    result: &TelegramApiResult,
) -> BotResult<bool> {
    if result.success {
        return Ok(false);
    }

    if is_blocked_user_telegram_failure(
        &subscription.channel_chat_id,
        result.status_code,
        result.error_text.as_deref(),
    ) {
        if let Ok(uid) = subscription.channel_chat_id.trim().parse::<i64>() {
            apply_blocked_user_transition(ctx, uid).await?;
            return Ok(true);
        }
    }

    if let Some(reason) =
        telegram_publication_pause_reason(result.status_code, result.error_text.as_deref())
    {
        pause_inaccessible_target(ctx, subscription, reason).await?;
        return Ok(true);
    }

    Ok(false)
}

/// Applies a blocked-user transition through `StateCommand::ApplyBlockedTransition` and queues Data API status.
pub async fn apply_blocked_user_transition(
    ctx: &PublishContext<'_>,
    user_id: i64,
) -> BotResult<()> {
    if user_id <= 0 {
        return Ok(());
    }
    ctx.ports
        .telegram
        .restore_private_recipient_blocked(&ctx.config.bot.bot_token, user_id);
    let _ = ctx.state.post(StateCommand::ApplyBlockedTransition {
        user_id,
        blocked: true,
        occurred_at_utc: ctx.now_utc,
        resume_publications: false,
        reply: None,
    });
    if ctx.config.data_api_configured() {
        if let Some(bot_id) = ctx.state.bot_user_id() {
            let db_path = ctx.config.state_db_path();
            let _ = ctx
                .ports
                .data_api_store
                .enqueue_status_transition(
                    &db_path,
                    &BotDataApiTelegramTransition {
                        bot_id,
                        telegram_user_id: user_id,
                        blocked: true,
                        occurred_at_utc: ctx.now_utc,
                    },
                )
                .await;
        }
    }
    Ok(())
}

/// Pauses a subscription whose destination Telegram chat was not found and notifies the owner once.
pub async fn pause_missing_subscription_chat(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
) -> BotResult<()> {
    pause_inaccessible_target(ctx, subscription, MISSING_TELEGRAM_CHAT_PAUSE_ERROR).await
}

pub(in crate::publication) async fn pause_inaccessible_target(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    reason: &'static str,
) -> BotResult<()> {
    let id = &subscription.subscription_id;
    if !ctx.state.snapshot().subscriptions.get(id).is_some_and(|s| {
        s.enabled
            && s.channel_chat_id == subscription.channel_chat_id
            && s.message_thread_id == subscription.message_thread_id
    }) {
        return Ok(());
    }
    ctx.state.post(StateCommand::PauseMissingChat {
        subscription_id: id.clone(),
        expected_chat: subscription.channel_chat_id.clone(),
        expected_thread: subscription.message_thread_id,
        reason,
        reply: None,
    })?;
    let mut paused = subscription.clone();
    paused.last_sync_error = Some(reason.into());
    deliver_missing_chat_owner_notice(ctx, &paused).await
}

/// Delivers the owner notice for a subscription paused due to `MISSING_TELEGRAM_CHAT_PAUSE_ERROR`.
pub async fn deliver_missing_chat_owner_notice(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
) -> BotResult<()> {
    if subscription.owner_user_id <= 0 {
        return Ok(());
    }
    let rights = subscription.last_sync_error.as_deref()
        == Some(crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR);
    let reason = if rights {
        crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR
    } else {
        MISSING_TELEGRAM_CHAT_PAUSE_ERROR
    };
    if subscription.last_owner_notified_sync_error.as_deref() == Some(reason) {
        return Ok(());
    }
    if !ctx
        .cooldowns
        .try_reserve_missing_chat_notice(&subscription.subscription_id, ctx.now_utc)
    {
        return Ok(());
    }

    let explanation = if rights {
        "бот не має права надсилати повідомлення в цей чат або канал"
    } else {
        "Telegram не знаходить чат або канал"
    };
    let text = format!(
        "⏸ Публікацію графіків призупинено, бо {explanation}.\n\n\
         Адреса: {}\n\
         Чат: {}\n\n\
         Перевірте, що бот доданий до потрібного чату або каналу та має право надсилати повідомлення. \
         Відкрийте «Канали/групи» (/channels), оберіть потрібне підключення та увімкніть надсилання після відновлення доступу. \
         Якщо чат змінився, підключіть потрібний чат заново. Збережені адреси та історію повідомлень не видалено.",
        sanitize_for_telegram_html(&subscription.address_label),
        sanitize_for_telegram_html(&subscription.channel_display_name)
    );
    let owner_chat = subscription.owner_user_id.to_string();
    let res = ctx
        .ports
        .telegram
        .send_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: owner_chat.clone(),
                text,
                lane: ctx.lane,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: None,
                disable_notification: ctx.state.is_quiet_chat(&owner_chat, ctx.now_utc),
            },
        )
        .await?;

    let owner_blocked =
        is_blocked_user_telegram_failure(&owner_chat, res.status_code, res.error_text.as_deref());
    if owner_blocked {
        apply_blocked_user_transition(ctx, subscription.owner_user_id).await?;
    }
    if res.success || owner_blocked {
        let _ = ctx.state.post(StateCommand::MarkMissingChatNotified {
            subscription_id: subscription.subscription_id.clone(),
            expected_chat: subscription.channel_chat_id.clone(),
            reason,
        });
        ctx.cooldowns
            .clear_missing_chat_notice_retry(&subscription.subscription_id);
    }
    Ok(())
}

pub(super) async fn delete_previous_message_or_warn(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    chat_id: &str,
    old_message_id: i32,
    warn_owner_on_failure: bool,
) -> BotResult<()> {
    let delete_res = ctx
        .ports
        .telegram
        .delete_message(&ctx.config.bot.bot_token, chat_id, old_message_id, ctx.lane)
        .await?;
    if !is_delete_message_result_successful(&delete_res) {
        tracing::warn!(
            status = ?delete_res.status_code,
            message_id = old_message_id,
            "Failed to delete previous schedule message"
        );
        if is_rate_limited(&delete_res) {
            ctx.cooldowns
                .start_cooldown(chat_id, &delete_res, ctx.now_utc, None)
                .await;
        } else if warn_owner_on_failure && subscription.owner_user_id > 0 {
            let owner_chat = subscription.owner_user_id.to_string();
            let text = format!(
                "⚠️ Новий графік опубліковано, але попередній не вдалося видалити. Якщо він ще в чаті, видаліть його вручну.\n{} ({})",
                sanitize_for_telegram_html(&subscription.address_label),
                sanitize_for_telegram_html(&subscription.channel_display_name)
            );
            let _ = ctx
                .ports
                .telegram
                .send_text(
                    &ctx.config.bot.bot_token,
                    SendTextRequest {
                        chat_id: owner_chat.clone(),
                        text,
                        lane: ctx.lane,
                        remove_reply_keyboard: false,
                        reply_to_message_id: None,
                        message_thread_id: None,
                        disable_notification: ctx.state.is_quiet_chat(&owner_chat, ctx.now_utc),
                    },
                )
                .await;
        }
    }
    Ok(())
}

pub(super) async fn correct_withdrawn_day(
    ctx: &PublishContext<'_>,
    sub: &mut ChannelSubscriptionState,
    root: &Value,
    tz: Tz,
    fingerprint: &str,
    revision: i64,
) -> BotResult<Option<PublishResult>> {
    let Some(key) = withdrawn_day_key(root, tz, ctx.now_utc) else {
        return Ok(None);
    };
    if !crate::publication::flow::is_mykolaiv_schedule_source(
        ctx.config
            .bot
            .region_sources
            .get(&sub.region_id)
            .map(String::as_str),
    ) {
        return Ok(None);
    }
    let Some(old) = sub
        .day_messages
        .get(&key)
        .cloned()
        .filter(|d| d.message_id > 0 && d.day_epoch.to_string() == key)
    else {
        return Ok(None);
    };
    if old.pending_publish_registered_at_utc.is_some_and(|t| {
        ctx.now_utc - t
            < Duration::seconds(PublishDeduplicationHelper::DEFAULT_PENDING_OPERATION_TTL_SECS)
    }) || ctx
        .cooldowns
        .is_cooling_down(&sub.channel_chat_id, ctx.now_utc)
    {
        return Ok(Some(PublishResult::ok(
            false,
            None,
            vec![],
            false,
            true,
            vec![],
        )));
    }
    let current = || {
        ctx.is_publication_snapshot_current(&sub.subscription_id, fingerprint, revision)
            && ctx
                .state
                .latest_subscription_for_publish(&sub.subscription_id)
                .and_then(|s| s.day_messages.get(&key).cloned())
                .is_some_and(|d| {
                    d.message_id == old.message_id
                        && d.content_hash == old.content_hash
                        && d.pending_publish_registered_at_utc
                            == old.pending_publish_registered_at_utc
                })
    };
    if !current() {
        return Ok(Some(PublishResult::superseded()));
    }
    let Some(day) = ctx.now_utc.with_timezone(&tz).date_naive().succ_opt() else {
        return Ok(None);
    };
    let body = format!(
        "⚠️ Миколаївобленерго прибрало графік на {}. Попередні години відключень більше не підтверджені. Повідомлю, коли з’явиться оновлений графік.",
        day.format("%d.%m.%Y")
    );
    let as_text = old.caption_frame.starts_with(TEXT_FALLBACK_FRAME)
        || is_no_outages_notice_content_hash(Some(&old.content_hash));
    let png = if as_text {
        None
    } else {
        match ctx
            .ports
            .renderer
            .render_withdrawal(day, &ctx.config.bot, &ctx.config.resolved_data_dir())
            .await
        {
            Ok(bytes) => bytes,
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(_) => {
                tracing::warn!("Withdrawal image unavailable, correcting caption");
                None
            }
        }
    };
    let replaced_image = png.is_some();
    let result = if let Some(png_bytes) = png {
        ctx.ports
            .telegram
            .edit_publication_photo(
                &ctx.config.bot.bot_token,
                EditPhotoMediaRequest {
                    chat_id: sub.channel_chat_id.clone(),
                    message_id: old.message_id,
                    png_bytes,
                    file_name: "schedule-withdrawn.png".into(),
                    caption: body.clone(),
                    lane: ctx.lane,
                },
                &current,
            )
            .await?
    } else {
        ctx.ports
            .telegram
            .edit_schedule_message(
                &ctx.config.bot.bot_token,
                dtek_net::telegram::ScheduleMessageEdit {
                    chat_id: &sub.channel_chat_id,
                    message_id: old.message_id,
                    body: &body,
                    as_text,
                },
                ctx.lane,
                &current,
            )
            .await?
    };
    if is_superseded_response(&result) || !current() {
        return Ok(Some(PublishResult::superseded()));
    }
    let missing = result.is_explicit_rejection
        && result
            .error_text
            .as_deref()
            .is_some_and(|e| e.to_ascii_lowercase().contains("message to edit not found"));
    if !result.success && !is_message_not_modified(&result) && !missing {
        if is_rate_limited(&result) {
            ctx.cooldowns
                .start_cooldown(&sub.channel_chat_id, &result, ctx.now_utc, None)
                .await;
        }
        return Ok(Some(PublishResult::telegram_failed(
            "Could not correct withdrawn schedule",
            result,
        )));
    }
    // Retire only the active publication cursor. Keep the edited post in
    // Telegram and allow an identical schedule to be published again.
    ctx.ports
        .state_store
        .delete_publication_day(&ctx.config.state_db_path(), &sub.subscription_id, &key)
        .await?;
    sub.day_messages.remove(&key);
    sub.updated_at_utc = ctx.now_utc;
    let _ = ctx
        .state
        .record_day_messages_removed(&sub.subscription_id, vec![key], ctx.now_utc);
    tracing::info!(day = %day, as_text, missing, replaced_image, "Mykolaiv withdrawn day reconciled");
    Ok(None)
}

/// The three all-clear paths must recheck the same subscription just before sending.
pub(super) async fn send_no_outages(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    fingerprint: &str,
    user_revision: i64,
    text: String,
) -> BotResult<TelegramApiResult> {
    let chat_id = &subscription.channel_chat_id;
    ctx.ports
        .telegram
        .send_publication_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.clone(),
                text,
                lane: ctx.lane,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: subscription.message_thread_id,
                disable_notification: ctx.state.is_quiet_chat(chat_id, ctx.now_utc),
            },
            &|| {
                ctx.is_publication_snapshot_current(
                    &subscription.subscription_id,
                    fingerprint,
                    user_revision,
                )
            },
        )
        .await
}
