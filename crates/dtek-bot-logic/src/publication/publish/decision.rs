use crate::outage_text::is_no_outages_notice_content_hash;
use crate::publication::flow::{
    data_api_subscription_to_lookup, is_caption_hash_bound_to, CaptionRefresh,
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use dtek_core::display::DayCaptionBuildResult;
use dtek_core::models::ChannelSubscriptionState;
use serde_json::Value;
use std::collections::HashSet;

/// Apply a regional selection before comparing, captioning or rendering.
/// The shared snapshot is never modified. Missing selected queues stay missing.
pub(crate) fn regional_selection(
    sub: &ChannelSubscriptionState,
    root: &Value,
) -> Option<(Value, String)> {
    let keys = &sub.post_appearance_settings.as_ref()?.selected_group_keys;
    if !sub.is_all_groups_subscription || keys.is_empty() {
        return None;
    }
    let selected: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let mut filtered = root.clone();
    if let Some(days) = filtered
        .pointer_mut("/fact/data")
        .and_then(Value::as_object_mut)
    {
        for groups in days.values_mut().filter_map(Value::as_object_mut) {
            groups.retain(|key, _| selected.contains(key.as_str()));
        }
    }
    for path in ["/preset/data", "/preset/sch_names"] {
        if let Some(labels) = filtered.pointer_mut(path).and_then(Value::as_object_mut) {
            labels.retain(|key, _| selected.contains(key.as_str()));
        }
    }
    filtered
        .as_object_mut()?
        .insert("selectedGroupsOnly".into(), Value::Bool(true));
    let json = filtered.to_string();
    Some((filtered, json))
}

pub(super) fn is_caption_refresh_current(
    sub: &ChannelSubscriptionState,
    refresh: &CaptionRefresh,
) -> bool {
    let Some(current) = sub.day_messages.get(&refresh.day_key) else {
        return false;
    };
    current.message_id == refresh.message_id
        && is_caption_hash_bound_to(&current.caption_hash, current.message_id)
        && current.caption_hash == refresh.previous_caption_hash
        && current.caption_frame == refresh.frame
        && current.caption_hash != refresh.caption_hash
        && !is_no_outages_notice_content_hash(Some(&current.content_hash))
}

/// Never infer a withdrawal from a transport error or a filtered day.
/// A delayed pass must not withdraw today's schedule after midnight.
pub(in crate::publication) fn withdrawn_day_key(
    root: &Value,
    tz: Tz,
    now: DateTime<Utc>,
) -> Option<String> {
    let epoch = root.get("mykolaivWithdrawnDay")?.as_i64()?;
    let date = now.with_timezone(&tz).date_naive().succ_opt()?;
    let day = dtek_core::time::local_day_epoch(date, tz);
    let days = root.get("fact")?.get("data")?.as_object()?;
    (day == epoch && !days.contains_key(&epoch.to_string())).then(|| epoch.to_string())
}

/// Verifies a Data API personal address row for `subscription` using `data_api_subscription_to_lookup`.
#[must_use]
pub fn validate_personal_address_group(
    subscription: &ChannelSubscriptionState,
    personal: &dtek_core::models::DtekDataApiSubscription,
) -> Option<(String, String)> {
    let lookup = data_api_subscription_to_lookup(
        personal,
        subscription.group_key.as_deref(),
        Some(&subscription.selected_line_id),
        subscription.last_confirmed_line_count,
        subscription.line_selection_needs_confirmation,
    );
    if !lookup.success {
        return None;
    }
    let gk = lookup.group_key?;
    let gl = lookup.group_label.unwrap_or_else(|| gk.clone());
    Some((gk, gl))
}

/// A first-send reservation has no published baseline. An empty summary
/// and an all-clear both strip to "", but neither may suppress a first send.
pub(super) fn only_status_changed(group_changed: bool, previous: &str, current: &str) -> bool {
    !group_changed
        && !previous.is_empty()
        && previous != current
        && DayCaptionBuildResult::strip_status(previous)
            == DayCaptionBuildResult::strip_status(current)
}

#[cfg(test)]
mod tests {
    use super::only_status_changed;

    #[test]
    fn status_change_requires_an_existing_baseline_and_same_group() {
        let clear = "відключень за графіком не очікується";
        let partial = "неповний графік; 14:00–15:00";
        assert!(!only_status_changed(false, "", clear));
        assert!(only_status_changed(false, partial, "14:00–15:00"));
        assert!(!only_status_changed(true, partial, "14:00–15:00"));
        assert!(!only_status_changed(false, partial, "14:00–16:00"));
    }
}
