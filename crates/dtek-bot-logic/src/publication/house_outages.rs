//! Real-time DTEK house-outage push notifications (`HouseOutageNotifications.cs`).

use std::collections::HashSet;

use parking_lot::Mutex;

use dtek_core::models::{
    ChannelSubscriptionState, DtekDataApiSubscription, HouseOutageNotificationClaim,
    HouseOutageObservation, HouseOutageTargetReservation,
};

use crate::error::{BotLogicError, BotResult};
use crate::outage_text::{build_house_outage_notification_text, HouseOutageNoticeView};
use crate::ports::{SendLane, SendTextRequest};
use crate::publication::flow::{
    data_api_address_matches, house_notice_retry_delay, house_outage_target,
    interactive_sync_target, publication_snapshot_fingerprint, read_house_outage_observation,
    supports_dtek_house_outage_notifications,
};
use crate::publication::publish::{handle_telegram_chat_failure, PublishContext};

/// Coordinates in-flight house-outage target deduplication across concurrent address events.
#[derive(Debug, Default)]
pub struct HouseOutageCoordinator {
    in_flight_targets: Mutex<HashSet<String>>,
}

impl HouseOutageCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn try_acquire(&self, target: &str) -> Option<InFlightTargetGuard<'_>> {
        let mut guard = self.in_flight_targets.lock();
        if !guard.insert(target.to_string()) {
            return None;
        }
        Some(InFlightTargetGuard {
            coordinator: self,
            target: target.to_string(),
        })
    }
}

struct InFlightTargetGuard<'a> {
    coordinator: &'a HouseOutageCoordinator,
    target: String,
}

impl Drop for InFlightTargetGuard<'_> {
    fn drop(&mut self) {
        self.coordinator
            .in_flight_targets
            .lock()
            .remove(&self.target);
    }
}

// A clearance has kind "none". Use the incident sent to this recipient for
// both the emergency-only filter and the sound preference.
fn is_emergency_notice(claim: &HouseOutageNotificationClaim) -> bool {
    if claim.observation.reported {
        claim.observation.is_emergency()
    } else {
        claim
            .previously_delivered
            .as_ref()
            .is_some_and(HouseOutageObservation::is_emergency)
    }
}

/// Checks whether subscription notification preferences allow delivering `claim`
/// (`HouseOutageNotifications.cs:138-145`).
#[must_use]
pub fn allows_house_outage_notice(
    local: &ChannelSubscriptionState,
    claim: &HouseOutageNotificationClaim,
) -> bool {
    if !local.notify_on_outage_info_changes {
        return false;
    }
    if local.dtek_outage_emergency_only && !is_emergency_notice(claim) {
        return false;
    }
    local.notify_on_restoration_time_changes
        || !claim
            .observation
            .is_only_restoration_time_change_from(claim.previously_delivered.as_ref())
}

fn to_notice_view(
    obs: &HouseOutageObservation,
    previously_delivered: Option<&HouseOutageObservation>,
) -> HouseOutageNoticeView {
    HouseOutageNoticeView {
        reported: obs.reported,
        kind: (!obs.kind.is_empty()).then(|| obs.kind.clone()),
        sub_type: (!obs.sub_type.is_empty()).then(|| obs.sub_type.clone()),
        reason: (!obs.reason.is_empty()).then(|| obs.reason.clone()),
        start_text: (!obs.start_text.is_empty()).then(|| obs.start_text.clone()),
        end_text: (!obs.end_text.is_empty()).then(|| obs.end_text.clone()),
        is_only_restoration_time_change: obs
            .is_only_restoration_time_change_from(previously_delivered),
    }
}

/// Processes a house-outage observation from `DtekDataApiSubscription` for `local`.
///
/// Enforces `notify_on_outage_info_changes`, `dtek_outage_emergency_only`, and
/// `notify_on_restoration_time_changes`, claims via `ops_store.observe_and_claim_house_outage`,
/// rechecks central Data API before sending, reserves shared chat/topic target via
/// `ops_store.reserve_house_outage_target`, sends formatted Ukrainian notice on
/// [`SendLane::Background`], and acks or retries cleanly.
///
/// Returns `Ok(true)` when handled (including no-op / outbox-owned retries) and `Ok(false)` when
/// deferred due to an in-flight target lock or transient pre-send failure.
pub async fn process_house_outage_notification(
    coordinator: &HouseOutageCoordinator,
    ctx: &PublishContext<'_>,
    local: &ChannelSubscriptionState,
    personal: &DtekDataApiSubscription,
    expected_target: &str,
    _change_cursor: Option<i64>,
) -> BotResult<bool> {
    let user_revision = ctx.state.data_api_user_revision(local.owner_user_id);
    let fingerprint = publication_snapshot_fingerprint(local);
    let address_epoch = || {
        ctx.state
            .scoped_reminder_epoch(&personal.source_id, true, personal.address_id.as_deref())
    };
    let observed_epoch = address_epoch();
    if !supports_dtek_house_outage_notifications(local)
        || !ctx.is_requested_publication_current(
            &local.subscription_id,
            expected_target,
            user_revision,
        )
        || !data_api_address_matches(local, personal)
    {
        return Ok(true);
    }

    let Some(api) = ctx.ports.data_api.as_deref() else {
        return Ok(true);
    };

    let target = house_outage_target(local);
    let Some(_guard) = coordinator.try_acquire(&target) else {
        return Ok(false);
    };

    let db_path = ctx.config.state_db_path();
    let observation = read_house_outage_observation(personal);

    let claim = ctx
        .ports
        .ops_store
        .observe_and_claim_house_outage(
            &db_path,
            &local.subscription_id,
            &target,
            observation.as_ref(),
            local.notify_on_outage_info_changes,
            ctx.now_utc,
            local.dtek_outage_emergency_only,
            local.notify_on_restoration_time_changes,
        )
        .await?;

    let Some(claim) = claim else {
        return Ok(true);
    };

    // Re-read current subscription preferences from state snapshot before sending.
    let current_matches = || -> bool {
        if address_epoch() != observed_epoch
            || !ctx.is_publication_snapshot_current(
                &local.subscription_id,
                &fingerprint,
                user_revision,
            )
            || !ctx.is_requested_publication_current(
                &local.subscription_id,
                expected_target,
                user_revision,
            )
        {
            return false;
        }
        let snap = ctx.state.snapshot();
        snap.subscriptions
            .get(&local.subscription_id)
            .is_some_and(|curr| allows_house_outage_notice(curr, &claim))
    };

    if !current_matches() {
        let _ = ctx
            .ports
            .ops_store
            .retry_house_outage(&db_path, &claim, ctx.now_utc)
            .await;
        return Ok(true);
    }

    // Recheck central Data API immediately before sending.
    let latest = match api
        .get_subscription_fresh(local.owner_user_id, personal.id)
        .await
    {
        Ok(row) => row,
        Err(error) => {
            let retry_at = match &error {
                BotLogicError::DataApi {
                    status_code: Some(429),
                    retry_after_secs,
                    ..
                } => {
                    let seconds = retry_after_secs.unwrap_or(60).clamp(30, 86_400);
                    ctx.now_utc + chrono::Duration::seconds(seconds as i64)
                }
                _ => ctx.now_utc,
            };
            ctx.ports
                .ops_store
                .retry_house_outage(&db_path, &claim, retry_at)
                .await?;
            return match error {
                BotLogicError::Cancelled
                | BotLogicError::DataApi {
                    status_code: Some(429),
                    ..
                } => Err(error),
                _ => Ok(false),
            };
        }
    };

    let latest_obs = read_house_outage_observation(&latest);
    if !current_matches()
        || latest.id != personal.id
        || latest.address_id != personal.address_id
        || !data_api_address_matches(local, &latest)
    {
        let _ = ctx
            .ports
            .ops_store
            .retry_house_outage(&db_path, &claim, ctx.now_utc)
            .await;
        return Ok(true);
    }
    if latest_obs
        .as_ref()
        .map(HouseOutageObservation::event_key)
        .as_deref()
        != Some(claim.observation.event_key().as_str())
    {
        if latest_obs.is_some() {
            // A newer observation superseded the claimed one; defer so the change-feed retries
            // immediately and observes the replacement event.
            let _ = ctx
                .ports
                .ops_store
                .retry_house_outage(&db_path, &claim, ctx.now_utc)
                .await;
            return Ok(false);
        }
        // Data API no longer reports an outage observation for this address; back off in SQLite
        // and finish the change-feed item so we don't spin infinitely re-claiming the stale row.
        let _ = ctx
            .ports
            .ops_store
            .retry_house_outage(&db_path, &claim, ctx.now_utc + chrono::Duration::minutes(5))
            .await;
        return Ok(true);
    }

    // Reserve shared chat/topic target so sibling power lines of the same house don't duplicate.
    let reservation = match ctx
        .ports
        .ops_store
        .reserve_house_outage_target(&db_path, &claim, ctx.now_utc)
        .await
    {
        Ok(res) => res,
        Err(_) => {
            let _ = ctx
                .ports
                .ops_store
                .retry_house_outage(&db_path, &claim, ctx.now_utc)
                .await;
            return Ok(false);
        }
    };

    match reservation.status {
        HouseOutageTargetReservation::AlreadySent => {
            ctx.ports
                .ops_store
                .acknowledge_house_outage_sibling(&db_path, &claim)
                .await?;
            return Ok(true);
        }
        HouseOutageTargetReservation::InFlight => {
            // SQLite outbox owns the delayed retry window (`reservation.retry_at`).
            ctx.ports
                .ops_store
                .retry_house_outage(&db_path, &claim, reservation.retry_at)
                .await?;
            return Ok(true);
        }
        HouseOutageTargetReservation::Reserved => {}
    }

    // A pause, settings change or target change can occur during the SQLite reservation.
    if !current_matches() {
        ctx.ports
            .ops_store
            .retry_house_outage(&db_path, &claim, ctx.now_utc)
            .await?;
        return Ok(true);
    }
    let mut current_view = to_notice_view(&claim.observation, claim.previously_delivered.as_ref());
    current_view.end_text = crate::outage_text::current_estimate(&latest, ctx.now_utc);
    let prev_view = claim
        .previously_delivered
        .as_ref()
        .map(|prev| to_notice_view(prev, None));
    let text = build_house_outage_notification_text(
        &super::public_address_label(local),
        &current_view,
        prev_view.as_ref(),
    );
    let quiet = ctx.state.is_quiet_chat(&local.channel_chat_id, ctx.now_utc)
        || (is_emergency_notice(&claim)
            && local
                .post_appearance_settings
                .as_ref()
                .is_some_and(|s| !s.emergency_sound_enabled));

    let res = ctx
        .ports
        .telegram
        .send_publication_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: local.channel_chat_id.clone(),
                text,
                lane: SendLane::Background,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: local.message_thread_id,
                disable_notification: quiet,
            },
            &current_matches,
        )
        .await?;

    if let Some(id) = res.message_id.filter(|id| res.success && *id > 0) {
        let expiry = local
            .post_appearance_settings
            .as_ref()
            .map(|p| p.emergency_delete_minutes)
            .filter(|m| matches!(m, 5 | 10 | 15 | 30 | 60 | 120))
            .filter(|_| {
                is_emergency_notice(&claim)
                    && !claim
                        .observation
                        .is_only_restoration_time_change_from(claim.previously_delivered.as_ref())
            })
            .map(
                |minutes| dtek_storage::house_outage_notifications::NoticeExpiry {
                    bot_id: crate::data_api::resolve_data_api_bot_id(
                        ctx.state.bot_user_id(),
                        &ctx.config.bot.bot_token,
                    ),
                    chat_id: local.channel_chat_id.clone(),
                    message_id: id,
                    due: chrono::Utc::now() + chrono::Duration::minutes(i64::from(minutes)),
                },
            );
        ctx.ports
            .ops_store
            .acknowledge_house_outage(&db_path, &claim, expiry)
            .await?;
        return Ok(true);
    }

    if res.is_explicit_rejection {
        ctx.ports
            .ops_store
            .retry_house_outage(
                &db_path,
                &claim,
                ctx.now_utc + house_notice_retry_delay(&res),
            )
            .await?;
    }

    if ctx.is_requested_publication_current(&local.subscription_id, expected_target, user_revision)
    {
        let _ = handle_telegram_chat_failure(ctx, local, &res).await?;
    }

    // The independent retry loop owns deferred attempts after this point.
    Ok(true)
}

/// Process only the exact standalone Telegram IDs recorded at send time.
pub async fn expire_notices(
    ports: &crate::ports::BotPorts,
    config: &crate::ports::BotRuntimeConfig,
    bot_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> BotResult<()> {
    let Some(store) = ports.ops_store.notice_expiry_store() else {
        return Ok(());
    };
    let db = config.state_db_path();
    let storage = |err: dtek_storage::error::StorageError| BotLogicError::Storage(err.to_string());
    for job in store
        .due_expiries(&db, bot_id, now)
        .await
        .map_err(storage)?
    {
        let mut limited = false;
        let retry = if now - job.due > chrono::Duration::hours(44) {
            None
        } else {
            match ports
                .telegram
                .delete_message(
                    &config.bot.bot_token,
                    &job.chat_id,
                    job.message_id,
                    SendLane::Background,
                )
                .await
            {
                Ok(res) if super::flow::is_delete_message_result_successful(&res) => None,
                Ok(res) if super::flow::is_rate_limited(&res) => {
                    limited = true;
                    Some(now + house_notice_retry_delay(&res))
                }
                Ok(res) if matches!(res.status_code, Some(400 | 403)) => {
                    tracing::warn!("Emergency notice deletion rejected");
                    None
                }
                Ok(res) => Some(now + house_notice_retry_delay(&res)),
                Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                Err(_) => Some(now + chrono::Duration::minutes(1)),
            }
        };
        store
            .settle_expiry(&db, job, retry)
            .await
            .map_err(storage)?;
        if limited {
            break;
        }
    }
    Ok(())
}

/// Revisit durable pending events even if the change feed has gone quiet. Never
/// send the saved payload directly. Re-evaluate a fresh snapshot via the same
/// claim / coalescing / per-target reservation as a newly observed event.
pub async fn retry_due_house_outages(
    coordinator: &HouseOutageCoordinator,
    ctx: &PublishContext<'_>,
    cursor: &mut usize,
) -> BotResult<()> {
    if !ctx.config.bot.enabled || !ctx.config.data_api_configured() {
        return Ok(());
    }
    let Some(api) = ctx.ports.data_api.as_deref() else {
        return Ok(());
    };
    let path = ctx.config.state_db_path();
    let due = ctx
        .ports
        .ops_store
        .due_house_outages(&path, ctx.now_utc)
        .await?;
    if due.is_empty() {
        *cursor = 0;
        return Ok(());
    }
    let bot_id = crate::data_api::resolve_data_api_bot_id(
        ctx.state.bot_user_id(),
        &ctx.config.bot.bot_token,
    );
    let bindings = ctx.ports.data_api_store.get_bindings(&path, bot_id).await?;
    let mut checked = 0;
    let mut failures = 0;
    for _ in 0..due.len() {
        let (id, target) = &due[*cursor % due.len()];
        *cursor = (*cursor + 1) % due.len();
        let Some(local) = ctx.state.latest_subscription_for_publish(id) else {
            continue;
        };
        if !local.enabled
            || !local.notify_on_outage_info_changes
            || !supports_dtek_house_outage_notifications(&local)
            || house_outage_target(&local) != *target
        {
            continue;
        }
        let Some(binding) = bindings.get(id) else {
            continue;
        };
        if binding.bot_id != bot_id
            || binding.telegram_user_id != local.owner_user_id
            || binding.user_subscription_id <= 0
            || binding.address_id.as_deref().is_none_or(str::is_empty)
            || binding.street != local.street
            || binding.building != local.house
            || binding.settlement
                != crate::fingerprints::data_api_settlement(&local.region_id, &local.city)
        {
            continue;
        }
        checked += 1;
        let fresh = api
            .get_subscription_fresh(local.owner_user_id, binding.user_subscription_id)
            .await;
        match fresh {
            Ok(row)
                if row.id == binding.user_subscription_id
                    && row.source_id == binding.source_id
                    && row.address_id == binding.address_id
                    && data_api_address_matches(&local, &row)
                    && read_house_outage_observation(&row).is_some() =>
            {
                let expected = interactive_sync_target(&local);
                match process_house_outage_notification(
                    coordinator,
                    ctx,
                    &local,
                    &row,
                    &expected,
                    None,
                )
                .await
                {
                    Ok(true) => {}
                    Err(
                        err @ (BotLogicError::Cancelled
                        | BotLogicError::DataApi {
                            status_code: Some(429),
                            ..
                        }),
                    ) => return Err(err),
                    _ => failures += 1,
                }
            }
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(
                err @ BotLogicError::DataApi {
                    status_code: Some(429),
                    ..
                },
            ) => return Err(err),
            _ => failures += 1,
        }
        if checked >= 8 {
            break;
        }
    }
    if failures > 0 {
        tracing::warn!(
            checked,
            failures,
            "House outage retries deferred after live checks"
        );
    }
    Ok(())
}
