use super::delivery::is_superseded_response;
use super::PublishContext;
use crate::error::{BotLogicError, BotResult};
use crate::ports::FunnelStage;
use crate::publication::flow::{is_expired_publication_day, PendingPublishRollback, PublishResult};
use crate::state::StateCommand;
use chrono::Utc;
use chrono_tz::Tz;
use dtek_core::models::{
    ChannelSubscriptionState, DayMessageState, ResolvedAddressScheduleEntry, TelegramApiResult,
};
use dtek_core::schedule::PublishDeduplicationHelper;
use std::collections::HashSet;
use std::path::Path;

/// Persists a resolved-schedule audit row if `audit_db_path != state_db_path`.
pub async fn append_resolved_schedule_audit(
    ctx: &PublishContext<'_>,
    entry: &ResolvedAddressScheduleEntry,
) -> BotResult<()> {
    let audit_path = ctx.config.resolved_schedules_db_path();
    let state_path = ctx.config.state_db_path();
    if paths_match_case_insensitive(&audit_path, &state_path) {
        return Err(BotLogicError::Configuration(
            "Audit history and bot state paths must be different.".into(),
        ));
    }
    ctx.ports
        .ops_store
        .append_resolved_schedule(&audit_path, entry)
        .await
}

/// Checks if two paths refer to the same file path case-insensitively.
#[must_use]
pub fn paths_match_case_insensitive(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

// ── Internal Persistence Helpers ─────────────────────────────────────────────

pub(super) async fn save_unsent_notice(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    mut pending: DayMessageState,
) -> BotResult<()> {
    pending.pending_publish_registered_at_utc = None;
    save_day(ctx, subscription, day_key, pending).await
}

pub(super) async fn failed_no_outages_notice(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    pending: DayMessageState,
    result: TelegramApiResult,
) -> BotResult<PublishResult> {
    if result.is_explicit_rejection {
        save_unsent_notice(ctx, subscription, day_key, pending).await?;
    }
    if is_superseded_response(&result) {
        return Ok(PublishResult::superseded());
    }
    let err_msg = format!(
        "Telegram publish failed for day {day_key}. {}",
        result
            .error_text
            .as_deref()
            .unwrap_or("Unknown Telegram API error.")
    );
    Ok(PublishResult::telegram_failed(err_msg, result))
}

pub(super) async fn prepare_pending_publish_state(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    day_epoch: i64,
    message_state: Option<DayMessageState>,
    operation_key: String,
) -> BotResult<DayMessageState> {
    let pending = PublishDeduplicationHelper::mark_pending_send(
        message_state,
        day_epoch,
        operation_key,
        ctx.now_utc,
    );
    save_day(ctx, subscription, day_key, pending.clone()).await?;
    Ok(pending)
}

pub(super) async fn handle_photo_publish_failure(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    mut pending: DayMessageState,
    rollback: &PendingPublishRollback,
    send_res: &TelegramApiResult,
    _original_state: Option<&DayMessageState>,
) -> BotResult<()> {
    if !send_res.is_explicit_rejection {
        return Ok(());
    }
    if !rollback.had_state {
        let db_path = ctx.config.state_db_path();
        let _ = ctx
            .ports
            .state_store
            .delete_publication_day(&db_path, &subscription.subscription_id, day_key)
            .await;
        subscription.day_messages.remove(day_key);
        let _ = ctx.state.record_day_messages_removed(
            &subscription.subscription_id,
            vec![day_key.to_string()],
            ctx.now_utc,
        );
    } else {
        pending.content_hash = rollback.content_hash.clone();
        pending.notification_hash = rollback.notification_hash.clone();
        pending.schedule_slots_summary = rollback.schedule_slots_summary.clone();
        PublishDeduplicationHelper::clear_pending_send(&mut pending);
        save_day(ctx, subscription, day_key, pending).await?;
    }
    Ok(())
}

pub(super) fn persist_day_state_to_actor(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    day_state: DayMessageState,
) {
    subscription
        .day_messages
        .insert(day_key.to_string(), day_state.clone());
    subscription.updated_at_utc = ctx.now_utc;
    let _ = ctx
        .state
        .record_day_message_update(&subscription.subscription_id, day_key, day_state);
}

pub(super) fn prune_expired_day_messages(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    active_day_keys: &HashSet<String>,
    tz: Tz,
) {
    let obsolete: Vec<String> = subscription
        .day_messages
        .iter()
        .filter(|(k, v)| {
            !active_day_keys.contains(*k)
                && is_expired_publication_day(v.day_epoch, tz, ctx.now_utc)
        })
        .map(|(k, _)| k.clone())
        .collect();
    if obsolete.is_empty() {
        return;
    }
    for key in &obsolete {
        subscription.day_messages.remove(key);
    }
    subscription.updated_at_utc = ctx.now_utc;
    let _ =
        ctx.state
            .record_day_messages_removed(&subscription.subscription_id, obsolete, ctx.now_utc);
}

pub(super) async fn record_first_delivery(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    suitable: bool,
) {
    if !suitable {
        return;
    }
    let accepted_at = Utc::now();
    crate::publication::health::record_progress(
        ctx,
        subscription,
        dtek_storage::setup_attempts::Progress::Accepted,
        accepted_at,
    )
    .await;
    let Some(funnel_id) = subscription
        .assistant_funnel_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return;
    };
    if subscription.assistant_first_delivery_at_utc.is_some() {
        return;
    }
    let db_path = ctx.config.state_db_path();
    if let Ok(true) = ctx
        .ports
        .state_store
        .try_mark_assistant_first_delivery(
            &db_path,
            &subscription.subscription_id,
            funnel_id,
            accepted_at,
        )
        .await
    {
        subscription.assistant_first_delivery_at_utc = Some(accepted_at);
        let _ = ctx.state.post(StateCommand::MarkAssistantFirstDelivery {
            subscription_id: subscription.subscription_id.clone(),
            accepted_at_utc: accepted_at,
        });
        let chat_id = subscription
            .channel_chat_id
            .trim()
            .parse::<i64>()
            .unwrap_or(subscription.owner_user_id);
        ctx.ports.assistant.log_funnel_event(
            FunnelStage::FirstDelivery,
            subscription.owner_user_id,
            chat_id,
            funnel_id,
            None,
            Some(&subscription.subscription_id),
            true,
        );
    }
}

/// Record the durable receipt first. A failed write must not move the actor's
/// baseline forward, otherwise the next pass could silently skip the message.
pub(super) async fn save_day(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    state: DayMessageState,
) -> BotResult<()> {
    ctx.ports
        .state_store
        .save_publication_day(
            &ctx.config.state_db_path(),
            &subscription.subscription_id,
            day_key,
            &state,
        )
        .await?;
    persist_day_state_to_actor(ctx, subscription, day_key, state);
    Ok(())
}
