//! Reference schedule resolution and cooldown-gated owner notices.
//!
//! Ported from `TelegramChannelOutageBotHostedService.ReferenceSchedules.cs`.

use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    ChannelSubscriptionState, DtekAddressLookupDisposition, DtekAddressLookupResult,
    DtekDataApiRegionSchedule, DtekDataApiSubscription,
};

use crate::data_api::adapter::{resolve_target_day_epochs, to_legacy_publication_lookup};
use crate::data_api::routing::data_api_address_matches;
use crate::error::BotResult;
use crate::parsing::{is_within_quiet_hours, sanitize_for_telegram_html};
use crate::ports::{BotPorts, BotRuntimeConfig, SendLane, SendTextRequest};
use crate::state::StateHandle;

/// Result of attempting to send a cooldown-gated reference schedule owner notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceNoticeOutcome {
    /// Address is confirmed, disabled, mismatched, or lacks usable reference/missing-line condition.
    NotApplicable,
    /// Notice suppressed because cooldown window (`reference_schedule_notice_cooldown_hours`) has not elapsed.
    CooldownActive,
    /// Owner has blocked the bot in private chat; send skipped.
    RecipientBlocked,
    /// Owner notice delivered and cooldown timestamp persisted.
    Sent,
    /// Telegram API returned non-success result; cooldown not updated so next pass may retry.
    SendFailed,
}

/// Resolves a usable fallback reference schedule lookup when primary house facts are unavailable
/// or waiting (`ReferenceSchedules.cs:13-19`).
#[must_use]
pub fn usable_reference_schedule(
    local: &ChannelSubscriptionState,
    personal: Option<&DtekDataApiSubscription>,
    now_utc: DateTime<Utc>,
) -> Option<DtekAddressLookupResult> {
    let personal = personal?;
    if !personal.enabled
        || !personal.monitoring_active
        || !data_api_address_matches(local, personal)
    {
        return None;
    }
    let group_hint = local
        .last_confirmed_group_key
        .as_deref()
        .or(local.group_key.as_deref());
    let lookup = to_legacy_publication_lookup(
        personal,
        group_hint,
        Some(&local.selected_line_id),
        true,
        local.last_confirmed_line_count,
        local.line_selection_needs_confirmation,
        now_utc,
    );
    if lookup.success && lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly {
        Some(lookup)
    } else {
        None
    }
}

/// Returns `true` when `region` is fresh and has schedule data for `group` on at least one target day
/// (`ReferenceSchedules.cs:27-34`).
#[must_use]
pub fn has_reference_group_schedule(
    region: &DtekDataApiRegionSchedule,
    group: &str,
    config: &BotRuntimeConfig,
    now_utc: DateTime<Utc>,
) -> bool {
    if region.is_stale {
        return false;
    }
    let schedule = json!({
        "fact": region.fact,
        "preset": region.preset,
    });
    let zone = config.time_zone();
    resolve_target_day_epochs(&schedule, zone, now_utc)
        .into_iter()
        .any(|day| {
            ScheduleCaptionBuilder::build(&schedule, group, day, None, "", None, None, zone, None)
                .has_schedule_data
        })
}

/// Returns `true` when the house state is current & available, but the publication's
/// previously selected supplier line ID is absent from `state.lines`
/// (`ReferenceSchedules.cs:36-51`).
#[must_use]
pub fn selected_line_missing(row: &DtekDataApiSubscription, line_id: Option<&str>) -> bool {
    let Some(line_id) = line_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if line_id.starts_with("reference-")
        || !row.enabled
        || !row.monitoring_active
        || row.is_stale
        || row
            .data_status
            .as_ref()
            .is_some_and(|s| s.status != "current")
    {
        return false;
    }
    let Some(state) = row.state.as_ref().and_then(Value::as_object) else {
        return false;
    };
    if state.get("address_available").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(address) = state.get("address").and_then(Value::as_object) else {
        return false;
    };
    fn map_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
        obj.get(key).and_then(Value::as_str)
    }
    if (
        map_str(address, "source_id"),
        map_str(address, "settlement"),
        map_str(address, "street"),
        map_str(address, "building"),
    ) != (
        Some(row.source_id.as_str()),
        Some(row.settlement.as_str()),
        Some(row.street.as_str()),
        Some(row.building.as_str()),
    ) {
        return false;
    }
    let Some(lines) = state.get("lines").and_then(Value::as_array) else {
        return false;
    };
    lines.iter().all(|line| {
        line.as_object()
            .and_then(|obj| map_str(obj, "id"))
            .is_some_and(|id| !id.is_empty() && id != line_id)
    })
}

/// Returns `true` when supplier line numbering changed such that the selected line must be
/// re-confirmed by the owner (`ReferenceSchedules.cs:57-62`).
#[must_use]
pub fn line_selection_became_ambiguous(
    row: &DtekDataApiSubscription,
    publication: &ChannelSubscriptionState,
    now_utc: DateTime<Utc>,
) -> bool {
    if publication
        .manual_group_key
        .as_deref()
        .is_some_and(|g| !g.trim().is_empty())
    {
        return false;
    }
    if selected_line_missing(row, Some(&publication.selected_line_id)) {
        return true;
    }
    let group_hint = publication
        .last_confirmed_group_key
        .as_deref()
        .or(publication.group_key.as_deref());
    to_legacy_publication_lookup(
        row,
        group_hint,
        Some(&publication.selected_line_id),
        true,
        publication.last_confirmed_line_count,
        false,
        now_utc,
    )
    .requires_line_selection
}

/// Formats the Telegram HTML owner notice for a missing power line or unconfirmed reference schedule
/// (`ReferenceSchedules.cs:198-212`).
#[must_use]
pub fn build_reference_schedule_notice_text(
    address: &str,
    group_key: &str,
    line_id: Option<&str>,
    line_missing: bool,
    reference_available: bool,
    requires_line_selection: bool,
) -> String {
    let group = group_key.strip_prefix("GPV").unwrap_or(group_key);
    let safe_address = sanitize_for_telegram_html(address);
    let safe_group = sanitize_for_telegram_html(group);

    if line_missing {
        let safe_line = sanitize_for_telegram_html(line_id.unwrap_or(""));
        let fallback_line = if reference_available {
            format!("\n\nДовідковий графік за останньою відомою чергою {safe_group}.")
        } else {
            "\n\nРезервний графік недоступний.".to_string()
        };
        format!(
            "⚠️ ДТЕК добу не показує вибрану лінію {safe_line}.\nАдреса: {safe_address}.{fallback_line} Стан електропостачання не підтверджений. Перевіряємо автоматично.\n\nПеревірте вибір лінії в налаштуваннях адреси."
        )
    } else {
        let line_hint = if requires_line_selection {
            "\n\nПеревірте вибір лінії в налаштуваннях адреси."
        } else {
            ""
        };
        format!(
            "ℹ️ ДТЕК добу не підтверджує дані адреси: {safe_address}.\n\nДовідковий графік за останньою відомою чергою {safe_group}.\nПоточна черга й стан електропостачання не підтверджені. Перевіряємо автоматично.{line_hint}"
        )
    }
}

fn is_local_owner_chat_quiet(local: &ChannelSubscriptionState, now_utc: DateTime<Utc>) -> bool {
    if !local.enabled || local.channel_chat_id.trim() != local.owner_user_id.to_string() {
        return false;
    }
    let Some(pa) = &local.post_appearance_settings else {
        return false;
    };
    if !pa.quiet_hours_enabled {
        return false;
    }
    let hour = now_utc
        .with_timezone(&dtek_core::time::KYIV_TZ)
        .format("%H")
        .to_string()
        .parse::<u32>()
        .unwrap_or(0);
    is_within_quiet_hours(hour, pa.quiet_hours_start, pa.quiet_hours_end)
}

/// Evaluates whether a publication is running on a reference schedule (or missing its selected line)
/// and delivers a cooldown-gated private notice to the owner, respecting
/// `config.data_api.reference_schedule_notice_cooldown_hours` (`clamp(1, 168)`).
pub async fn maybe_send_reference_schedule_notice(
    db_path: &Path,
    config: &BotRuntimeConfig,
    local: &ChannelSubscriptionState,
    personal: &DtekDataApiSubscription,
    region: Option<&DtekDataApiRegionSchedule>,
    ports: &BotPorts,
    now_utc: DateTime<Utc>,
) -> BotResult<ReferenceNoticeOutcome> {
    maybe_send_reference_schedule_notice_with_state(
        db_path, config, local, personal, region, ports, None, now_utc,
    )
    .await
}

/// Evaluates whether a publication is running on a reference schedule (or missing its selected line)
/// and delivers a cooldown-gated private notice to the owner, consulting `state` (when provided)
/// or `local.post_appearance_settings` to honor Kyiv quiet hours (`disable_notification`).
#[allow(clippy::too_many_arguments)]
pub async fn maybe_send_reference_schedule_notice_with_state(
    db_path: &Path,
    config: &BotRuntimeConfig,
    local: &ChannelSubscriptionState,
    personal: &DtekDataApiSubscription,
    region: Option<&DtekDataApiRegionSchedule>,
    ports: &BotPorts,
    state: Option<&StateHandle>,
    now_utc: DateTime<Utc>,
) -> BotResult<ReferenceNoticeOutcome> {
    if !config.bot.enabled
        || !config.data_api.enabled
        || local.owner_user_id <= 0
        || !personal.enabled
        || !personal.monitoring_active
        || !data_api_address_matches(local, personal)
    {
        return Ok(ReferenceNoticeOutcome::NotApplicable);
    }

    let line_missing = selected_line_missing(personal, Some(&local.selected_line_id));
    let group_hint = local
        .last_confirmed_group_key
        .as_deref()
        .or(local.group_key.as_deref());
    let lookup = to_legacy_publication_lookup(
        personal,
        group_hint,
        Some(&local.selected_line_id),
        true,
        local.last_confirmed_line_count,
        local.line_selection_needs_confirmation,
        now_utc,
    );

    if lookup.success && lookup.disposition == DtekAddressLookupDisposition::Normal && !line_missing
    {
        return Ok(ReferenceNoticeOutcome::NotApplicable);
    }

    let reference_available = lookup.success
        && lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly
        && lookup
            .group_key
            .as_deref()
            .zip(region)
            .is_some_and(|(g, r)| has_reference_group_schedule(r, g, config, now_utc));

    if !line_missing && !reference_available {
        return Ok(ReferenceNoticeOutcome::NotApplicable);
    }

    let cooldown_hours = i64::from(
        config
            .data_api
            .reference_schedule_notice_cooldown_hours
            .clamp(1, 168),
    );
    if let Some(last_sent) = ports
        .data_api_store
        .get_reference_notice_at(db_path, &local.subscription_id)
        .await?
    {
        if now_utc - last_sent < Duration::hours(cooldown_hours) {
            return Ok(ReferenceNoticeOutcome::CooldownActive);
        }
    }

    if ports
        .telegram
        .is_private_recipient_blocked(&config.bot.bot_token, local.owner_user_id)
    {
        return Ok(ReferenceNoticeOutcome::RecipientBlocked);
    }

    let address = [
        personal.settlement.as_str(),
        personal.street.as_str(),
        personal.building.as_str(),
    ]
    .into_iter()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(", ");

    let group_key = lookup.group_key.as_deref().or(group_hint).unwrap_or("");
    let notice_text = build_reference_schedule_notice_text(
        &address,
        group_key,
        Some(&local.selected_line_id),
        line_missing,
        reference_available,
        lookup.requires_line_selection,
    );

    let owner_chat = local.owner_user_id.to_string();
    let disable_notification = state.map_or_else(
        || is_local_owner_chat_quiet(local, now_utc),
        |s| s.is_quiet_chat(&owner_chat, now_utc),
    );

    let result = ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: owner_chat,
                text: notice_text,
                lane: SendLane::Background,
                disable_notification,
                ..SendTextRequest::default()
            },
        )
        .await?;

    if result.success {
        ports
            .data_api_store
            .save_reference_notice_at(db_path, &local.subscription_id, now_utc)
            .await?;
        Ok(ReferenceNoticeOutcome::Sent)
    } else {
        Ok(ReferenceNoticeOutcome::SendFailed)
    }
}
