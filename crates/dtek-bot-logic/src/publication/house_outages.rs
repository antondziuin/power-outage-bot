//! Real-time DTEK house-outage push notifications (`HouseOutageNotifications.cs`).

use std::collections::HashSet;

use parking_lot::Mutex;

use dtek_core::models::{
    ChannelSubscriptionState, DtekDataApiSubscription, HouseOutageNotificationClaim,
    HouseOutageObservation, HouseOutageTargetReservation,
};

use crate::error::BotResult;
use crate::outage_text::{build_house_outage_notification_text, HouseOutageNoticeView};
use crate::ports::{SendLane, SendTextRequest};
use crate::publication::flow::{
    data_api_address_matches, house_notice_retry_delay, house_outage_target,
    read_house_outage_observation, supports_dtek_house_outage_notifications,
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
    let relevant_report = if claim.observation.reported {
        Some(&claim.observation)
    } else {
        claim.previously_delivered.as_ref()
    };
    if local.dtek_outage_emergency_only
        && !relevant_report.is_some_and(HouseOutageObservation::is_emergency)
    {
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
        if !ctx.is_requested_publication_current(
            &local.subscription_id,
            expected_target,
            user_revision,
        ) {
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
    let latest = match api.get_subscription(local.owner_user_id, personal.id).await {
        Ok(row) => row,
        Err(_) => {
            let _ = ctx
                .ports
                .ops_store
                .retry_house_outage(&db_path, &claim, ctx.now_utc)
                .await;
            return Ok(false);
        }
    };

    let latest_obs = read_house_outage_observation(&latest);
    if !current_matches() || !data_api_address_matches(local, &latest) {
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

    let current_view = to_notice_view(&claim.observation, claim.previously_delivered.as_ref());
    let prev_view = claim
        .previously_delivered
        .as_ref()
        .map(|prev| to_notice_view(prev, None));
    let text = build_house_outage_notification_text(
        &local.address_label,
        &current_view,
        prev_view.as_ref(),
    );
    let quiet = ctx.state.is_quiet_chat(&local.channel_chat_id, ctx.now_utc);

    let res = ctx
        .ports
        .telegram
        .send_text(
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
        )
        .await?;

    if res.success && res.message_id.is_some_and(|id| id > 0) {
        ctx.ports
            .ops_store
            .acknowledge_house_outage(&db_path, &claim)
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

    // Either SQLite scheduled `ready_at`/`uncertain_until` for delayed retry (picked up by
    // ScheduledSync), or chat failure was terminal. Returning `true` prevents a wasted 1s retry.
    Ok(true)
}
