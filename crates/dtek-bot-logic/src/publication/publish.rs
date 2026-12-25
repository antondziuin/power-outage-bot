//! Core day-schedule publication pipeline: personal & all-groups publishing, dedup & pending-send
//! guards, quiet-hours `disable_notification`, no-outages notices, in-place caption refresh,
//! photo regeneration, 403 blocked / missing-chat handling, and resolved-schedule audit persistence.

use crate::ports::{BotPorts, BotRuntimeConfig, SendLane};
use crate::publication::flow::{interactive_sync_target, publication_snapshot_fingerprint};
use crate::state::{is_subscription_recipient_blocked_in_state, StateHandle};
use chrono::{DateTime, Utc};

mod all_groups;
mod composition;
mod decision;
mod delivery;
mod persistence;
mod personal;
mod refresh;

pub use super::cooldown::ChatCooldownTracker;
pub use all_groups::publish_all_groups_today_and_tomorrow;
pub(crate) use decision::regional_selection;
pub use decision::validate_personal_address_group;
pub(super) use decision::withdrawn_day_key;
pub(super) use delivery::pause_inaccessible_target;
pub use delivery::{
    apply_blocked_user_transition, can_deliver_publication, deliver_missing_chat_owner_notice,
    handle_telegram_chat_failure, pause_missing_subscription_chat,
};
pub use persistence::{append_resolved_schedule_audit, paths_match_case_insensitive};
pub use personal::publish_today_and_tomorrow;
pub use refresh::{
    apply_caption_refreshes, regenerate_subscription_day_photos, PhotoRegenerationCounts,
};

const CHAT_REJECTION_COOLDOWN_SECS: i64 = 10 * 60;

/// Optional hook passed during regional fan-out to enforce chat minute quotas and count accepted sends.
pub trait RegionalQuotaHook: Send + Sync {
    fn record_render(&self, _elapsed: std::time::Duration) {}
    fn is_at_minute_limit(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool;
    fn record_accepted_send(&self, chat_id: &str, accepted_at_utc: DateTime<Utc>);
    fn is_current_version(&self) -> bool {
        true
    }
}

/// Shared execution context passed to publication functions.
#[derive(Clone, Copy)]
pub struct PublishContext<'a> {
    pub ports: &'a BotPorts,
    pub state: &'a StateHandle,
    pub config: &'a BotRuntimeConfig,
    pub cooldowns: &'a ChatCooldownTracker,
    pub lane: SendLane,
    pub now_utc: DateTime<Utc>,
    pub regional_quota: Option<&'a dyn RegionalQuotaHook>,
    pre_patch_fingerprint: Option<&'a str>,
}

impl<'a> PublishContext<'a> {
    #[must_use]
    pub fn new(
        ports: &'a BotPorts,
        state: &'a StateHandle,
        config: &'a BotRuntimeConfig,
        cooldowns: &'a ChatCooldownTracker,
        lane: SendLane,
        now_utc: DateTime<Utc>,
    ) -> Self {
        Self {
            ports,
            state,
            config,
            cooldowns,
            lane,
            now_utc,
            regional_quota: None,
            pre_patch_fingerprint: None,
        }
    }

    #[must_use]
    pub fn with_now_utc(mut self, now_utc: DateTime<Utc>) -> Self {
        self.now_utc = now_utc;
        self
    }

    #[must_use]
    pub fn with_regional_quota(mut self, hook: &'a dyn RegionalQuotaHook) -> Self {
        self.regional_quota = Some(hook);
        self
    }

    #[must_use]
    pub fn with_pre_patch_fingerprint(mut self, fingerprint: Option<&'a str>) -> Self {
        self.pre_patch_fingerprint = fingerprint;
        self
    }

    /// Checks whether a subscription snapshot is still enabled, unblocked, and unchanged in state.
    #[must_use]
    pub fn is_publication_snapshot_current(
        &self,
        subscription_id: &str,
        expected_fingerprint: &str,
        expected_user_revision: i64,
    ) -> bool {
        if !self.config.bot.enabled {
            return false;
        }
        if let Some(hook) = self.regional_quota {
            if !hook.is_current_version() {
                return false;
            }
        }
        let snap = self.state.snapshot();
        let Some(mut current) = snap.subscriptions.get(subscription_id).cloned() else {
            return false;
        };
        self.state.apply_live_publication_overlay(&mut current);
        let current_fp = publication_snapshot_fingerprint(&current);
        current.enabled
            && !is_subscription_recipient_blocked_in_state(&snap, &current, 0)
            && !self
                .ports
                .telegram
                .is_private_recipient_blocked(&self.config.bot.bot_token, current.owner_user_id)
            && (current_fp == expected_fingerprint
                || self
                    .pre_patch_fingerprint
                    .is_some_and(|pre| current_fp == pre))
            && self.state.data_api_user_revision(current.owner_user_id) == expected_user_revision
    }

    /// Checks whether a subscription target (`InteractiveSyncTarget`) is still current.
    #[must_use]
    pub fn is_requested_publication_current(
        &self,
        subscription_id: &str,
        expected_target: &str,
        expected_user_revision: i64,
    ) -> bool {
        if !self.config.bot.enabled {
            return false;
        }
        let snap = self.state.snapshot();
        let Some(mut current) = snap.subscriptions.get(subscription_id).cloned() else {
            return false;
        };
        self.state.apply_live_publication_overlay(&mut current);
        current.enabled
            && !is_subscription_recipient_blocked_in_state(&snap, &current, 0)
            && interactive_sync_target(&current) == expected_target
            && self.state.data_api_user_revision(current.owner_user_id) == expected_user_revision
    }

    fn should_defer_send(&self, chat_id: &str) -> bool {
        self.cooldowns.is_cooling_down(chat_id, self.now_utc)
            || self
                .regional_quota
                .is_some_and(|hook| hook.is_at_minute_limit(chat_id, self.now_utc))
    }

    fn record_accepted_send(&self, chat_id: &str) {
        if let Some(hook) = self.regional_quota {
            hook.record_accepted_send(chat_id, self.now_utc);
        }
    }
}

/// Optional group-change and no-outages flags for [`publish_today_and_tomorrow`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PublishDayOptions<'a> {
    pub group_changed: bool,
    pub previous_group_key: Option<&'a str>,
    pub current_group_key: Option<&'a str>,
    pub publish_no_outages_today_notice: bool,
    pub fresh_outage_info: Option<&'a str>,
}
