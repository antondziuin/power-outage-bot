//! Reference schedule resolution and 24-hour-delayed owner notices.
//!
//! Ported from `TelegramChannelOutageBotHostedService.ReferenceSchedules.cs` and
//! `BotDataApiStateStore.ReferenceNotices.cs`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use tracing::{info, warn};

use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    BotDataApiBinding, BotDataApiBootstrapPhase, ChannelSubscriptionState,
    DtekAddressLookupDisposition, DtekAddressLookupResult, DtekDataApiRegionSchedule,
    DtekDataApiSubscription,
};

use crate::data_api::adapter::{resolve_target_day_epochs, to_legacy_publication_lookup};
use crate::data_api::routing::{data_api_address_matches, is_data_api_personal_address};
use crate::error::{BotLogicError, BotResult};
use crate::parsing::sanitize_for_telegram_html;
use crate::ports::{
    BotPorts, BotRuntimeConfig, ObserveReferenceScheduleRequest, SendLane, SendTextRequest,
};
use crate::state::StateHandle;

const MAX_DELIVERIES_PER_TICK: usize = 10;
const SUBSCRIPTIONS_PAGE_LIMIT: i32 = 100;

/// Outcome of observing an address for reference-schedule / missing-line owner notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceNoticeObservationOutcome {
    /// Feature disabled, invalid identity, or missing API configuration.
    Ignored,
    /// Address is in a transient non-confirmed, non-fallback state; existing observation unchanged.
    Unchanged,
    /// Address confirmed normal or inactive; any pending fallback notice was cleared.
    Cleared,
    /// Address entered or remained in unconfirmed reference/missing-line state (subject to 24h delay).
    RecordedUnconfirmed,
}

/// Cross-sweep in-memory cache for [`refresh_reference_schedule_notices_with_cache`] that avoids
/// redundant `get_bootstrap()` HTTP fetches and redundant SQLite clear writes for addresses that
/// were already confirmed healthy during this process lifetime.
#[derive(Debug, Default)]
pub struct ReferenceNoticeScanCache {
    bootstrap_owners_bot_id: Option<i64>,
    bootstrap_owners: Vec<i64>,
    known_confirmed: HashSet<(i64, i64)>,
}

/// Summary counters for one [`deliver_reference_schedule_notices`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReferenceNoticeDeliverySummary {
    pub claimed: usize,
    pub delivered: usize,
    pub cleared: usize,
    pub deferred: usize,
    pub blocked: usize,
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

fn reference_notice_binding(
    bot_id: i64,
    owner_user_id: i64,
    row: &DtekDataApiSubscription,
) -> Option<BotDataApiBinding> {
    let user_subscription_id = if row.id > 0 {
        row.id
    } else {
        row.user_subscription_id
    };
    if bot_id <= 0
        || owner_user_id <= 0
        || user_subscription_id <= 0
        || row.source_id.trim().is_empty()
        || row.building.trim().is_empty()
        || (row.settlement.trim().is_empty() && row.street.trim().is_empty())
    {
        return None;
    }
    Some(BotDataApiBinding {
        bot_id,
        legacy_subscription_id: "reference-notice".to_owned(),
        telegram_user_id: owner_user_id,
        user_subscription_id,
        address_id: None,
        source_id: row.source_id.clone(),
        settlement: row.settlement.clone(),
        street: row.street.clone(),
        building: row.building.clone(),
        last_synchronized_at_utc: DateTime::<Utc>::UNIX_EPOCH,
        mapping_generation: String::new(),
    })
}

/// Records an address observation in `bot_data_api_address_fallback_notices`
/// (`ReferenceSchedules.cs:64-101`).
///
/// Never sends Telegram messages directly: entering `ReferenceOnly` or `selected_line_missing`
/// starts a 24-hour continuous unconfirmed grace period (`first_unconfirmed_at_utc`), while a
/// confirmed `Normal` state (or inactive address) immediately clears any pending notice.
#[allow(clippy::too_many_arguments)]
pub async fn observe_reference_address(
    db_path: &Path,
    config: &BotRuntimeConfig,
    bot_id: i64,
    owner_user_id: i64,
    personal: &DtekDataApiSubscription,
    local: Option<&ChannelSubscriptionState>,
    region: Option<&DtekDataApiRegionSchedule>,
    ports: &BotPorts,
    state: Option<&StateHandle>,
    now_utc: DateTime<Utc>,
) -> BotResult<ReferenceNoticeObservationOutcome> {
    observe_reference_address_inner(
        db_path,
        config,
        bot_id,
        owner_user_id,
        personal,
        local,
        region,
        ports,
        state,
        None,
        None,
        now_utc,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn observe_reference_address_inner(
    db_path: &Path,
    config: &BotRuntimeConfig,
    bot_id: i64,
    owner_user_id: i64,
    personal: &DtekDataApiSubscription,
    local: Option<&ChannelSubscriptionState>,
    region: Option<&DtekDataApiRegionSchedule>,
    ports: &BotPorts,
    state: Option<&StateHandle>,
    owner_subs: Option<&[&ChannelSubscriptionState]>,
    known_confirmed: Option<&mut HashSet<(i64, i64)>>,
    now_utc: DateTime<Utc>,
) -> BotResult<ReferenceNoticeObservationOutcome> {
    if !config.bot.enabled
        || !config.data_api.enabled
        || config.data_api.base_url.trim().is_empty()
    {
        return Ok(ReferenceNoticeObservationOutcome::Ignored);
    }
    let Some(binding) = reference_notice_binding(bot_id, owner_user_id, personal) else {
        return Ok(ReferenceNoticeObservationOutcome::Ignored);
    };

    // One owner's address may have several publications with different selected lines.
    // A healthy sibling must not cancel a missing-line notice for another selection.
    let snapshot_guard = if owner_subs.is_none() {
        state.map(StateHandle::snapshot)
    } else {
        None
    };

    let mut newly_ambiguous: Vec<ChannelSubscriptionState> = Vec::new();
    let mut sibling_missing_line: Option<&ChannelSubscriptionState> = None;

    if let Some(subs) = owner_subs {
        for &candidate in subs {
            if !candidate.is_all_groups_subscription
                && candidate
                    .manual_group_key
                    .as_deref()
                    .is_none_or(|m| m.trim().is_empty())
                && data_api_address_matches(candidate, personal)
            {
                if !candidate.line_selection_needs_confirmation
                    && line_selection_became_ambiguous(personal, candidate, now_utc)
                {
                    newly_ambiguous.push(candidate.clone());
                }
                if sibling_missing_line.is_none()
                    && selected_line_missing(personal, Some(&candidate.selected_line_id))
                {
                    sibling_missing_line = Some(candidate);
                }
            }
        }
    } else if let Some(snap) = snapshot_guard.as_ref() {
        for candidate in snap.subscriptions.values() {
            if candidate.owner_user_id == owner_user_id
                && !candidate.is_all_groups_subscription
                && candidate
                    .manual_group_key
                    .as_deref()
                    .is_none_or(|m| m.trim().is_empty())
                && data_api_address_matches(candidate, personal)
            {
                if !candidate.line_selection_needs_confirmation
                    && line_selection_became_ambiguous(personal, candidate, now_utc)
                {
                    newly_ambiguous.push(candidate.clone());
                }
                if sibling_missing_line.is_none()
                    && selected_line_missing(personal, Some(&candidate.selected_line_id))
                {
                    sibling_missing_line = Some(candidate);
                }
            }
        }
    }

    if let Some(handle) = state {
        if !newly_ambiguous.is_empty() {
            let owner_rev = handle.data_api_user_revision(owner_user_id);
            for candidate in &newly_ambiguous {
                let patch = crate::state::SubscriptionSyncPatch {
                    subscription_id: candidate.subscription_id.clone(),
                    expected_target: crate::publication::interactive_sync_target(candidate),
                    expected_owner_revision: owner_rev,
                    group_key: candidate.group_key.clone(),
                    group_label: candidate.group_label.clone(),
                    last_confirmed_group_key: candidate.last_confirmed_group_key.clone(),
                    last_confirmed_line_count: candidate.last_confirmed_line_count,
                    line_selection_needs_confirmation: true,
                    selected_line_id: candidate.selected_line_id.clone(),
                    last_outage_info_text: candidate.last_outage_info_text.clone(),
                    last_outage_info_change_key: candidate.last_outage_info_change_key.clone(),
                    updated_at_utc: now_utc,
                };
                let _ = handle.record_subscription_sync_patch(patch);
            }
        }
    }
    let effective_local = sibling_missing_line.or(local);

    let selected_line_id = effective_local
        .map(|l| l.selected_line_id.as_str())
        .filter(|s| !s.trim().is_empty());
    let line_missing = selected_line_missing(personal, selected_line_id);
    let group_hint = effective_local.and_then(|l| {
        l.last_confirmed_group_key
            .as_deref()
            .or(l.group_key.as_deref())
    });
    let previous_line_count = effective_local.map_or(0, |l| l.last_confirmed_line_count);
    let line_selection_needs_confirmation =
        effective_local.is_some_and(|l| l.line_selection_needs_confirmation);

    let lookup = to_legacy_publication_lookup(
        personal,
        group_hint,
        selected_line_id,
        true,
        previous_line_count,
        line_selection_needs_confirmation,
        now_utc,
    );

    let confirmed = lookup.success && lookup.disposition == DtekAddressLookupDisposition::Normal;
    let reference = lookup.success
        && lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly
        && lookup
            .group_key
            .as_deref()
            .zip(region)
            .is_some_and(|(g, r)| has_reference_group_schedule(r, g, config, now_utc));

    if !confirmed && !reference && !line_missing && personal.enabled && personal.monitoring_active {
        return Ok(ReferenceNoticeObservationOutcome::Unchanged);
    }

    let reference_group = if reference {
        lookup.group_key.clone()
    } else if line_missing {
        group_hint.map(str::to_owned)
    } else {
        None
    };

    let recorded_unconfirmed = line_missing
        || reference_group
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty());
    let confirmed_key = (owner_user_id, binding.user_subscription_id);

    // Skip redundant SQLite clear writes when this address was already confirmed healthy
    // during this process lifetime (either via the owner sweep or via ScheduledSync) and remains healthy.
    if !recorded_unconfirmed {
        let already_confirmed = known_confirmed
            .as_deref()
            .is_some_and(|cache| cache.contains(&confirmed_key))
            || state.is_some_and(|handle| {
                handle.is_reference_address_confirmed(confirmed_key.0, confirmed_key.1)
            });
        if already_confirmed {
            return Ok(ReferenceNoticeObservationOutcome::Cleared);
        }
    }

    let cooldown = Duration::hours(i64::from(
        config
            .data_api
            .reference_schedule_notice_cooldown_hours
            .clamp(1, 168),
    ));

    ports
        .data_api_store
        .observe_reference_schedule(
            db_path,
            ObserveReferenceScheduleRequest {
                api_base_url: config.data_api.base_url.clone(),
                binding,
                reference_group: reference_group.clone(),
                now_utc,
                cooldown,
                selected_line_id: selected_line_id.map(str::to_owned),
                previous_line_count,
                line_selection_needs_confirmation: line_selection_needs_confirmation
                    || lookup.requires_line_selection,
                selected_line_missing: line_missing,
            },
        )
        .await?;

    if let Some(cache) = known_confirmed {
        if recorded_unconfirmed {
            cache.remove(&confirmed_key);
        } else {
            cache.insert(confirmed_key);
        }
    }
    if let Some(handle) = state {
        handle.set_reference_address_confirmed(
            confirmed_key.0,
            confirmed_key.1,
            !recorded_unconfirmed,
        );
    }

    Ok(if recorded_unconfirmed {
        ReferenceNoticeObservationOutcome::RecordedUnconfirmed
    } else {
        ReferenceNoticeObservationOutcome::Cleared
    })
}

/// Periodically observes all known Data API owners' addresses so both active and paused/background
/// addresses enter or exit the 24-hour unconfirmed grace window reliably
/// (`ReferenceSchedules.cs:103-145`).
pub async fn refresh_reference_schedule_notices(
    db_path: &Path,
    config: &BotRuntimeConfig,
    bot_id: i64,
    ports: &BotPorts,
    state: &StateHandle,
    now_utc: DateTime<Utc>,
) -> BotResult<usize> {
    let mut cache = ReferenceNoticeScanCache::default();
    refresh_reference_schedule_notices_with_cache(
        db_path,
        config,
        bot_id,
        ports,
        state,
        &mut cache,
        now_utc,
    )
    .await
}

/// Stateful variant of [`refresh_reference_schedule_notices`] reusing [`ReferenceNoticeScanCache`]
/// across sweeps to avoid redundant `get_bootstrap()` calls and redundant SQLite clear writes.
pub async fn refresh_reference_schedule_notices_with_cache(
    db_path: &Path,
    config: &BotRuntimeConfig,
    bot_id: i64,
    ports: &BotPorts,
    state: &StateHandle,
    cache: &mut ReferenceNoticeScanCache,
    now_utc: DateTime<Utc>,
) -> BotResult<usize> {
    if !config.bot.enabled || !config.data_api_configured() || bot_id <= 0 {
        return Ok(0);
    }
    let Some(api) = ports.data_api.as_deref() else {
        return Ok(0);
    };

    let snap = state.snapshot();
    let routing = state.data_api_routing(config);
    let mut owners: HashSet<i64> = HashSet::new();
    let mut subs_by_owner: HashMap<i64, Vec<&ChannelSubscriptionState>> = HashMap::new();
    for sub in snap.subscriptions.values() {
        if sub.owner_user_id > 0 {
            subs_by_owner.entry(sub.owner_user_id).or_default().push(sub);
            if is_data_api_personal_address(config, &routing, sub) {
                owners.insert(sub.owner_user_id);
            }
        }
    }

    if let Some(checkpoint) = routing.checkpoint.as_ref() {
        if checkpoint.phase != BotDataApiBootstrapPhase::Pending {
            if cache.bootstrap_owners_bot_id != Some(checkpoint.bot_id) {
                if let Ok(bootstrap) = api.get_bootstrap().await {
                    if bootstrap.completed && bootstrap.bot_id == Some(checkpoint.bot_id) {
                        if let Some(result) = bootstrap.result {
                            cache.bootstrap_owners = result
                                .owners
                                .into_iter()
                                .filter(|o| o.telegram_id > 0)
                                .map(|o| o.telegram_id)
                                .collect();
                            cache.bootstrap_owners_bot_id = Some(checkpoint.bot_id);
                        }
                    }
                }
            }
            for &owner_id in &cache.bootstrap_owners {
                owners.insert(owner_id);
            }
        }
    }

    let mut regions: HashMap<String, Option<DtekDataApiRegionSchedule>> = HashMap::new();
    let mut observed = 0usize;

    for owner in owners {
        let mut offset = 0i32;
        let mut rows = Vec::new();
        let mut fetch_ok = true;
        let mut rate_limited = false;
        loop {
            match api
                .get_subscriptions(owner, offset, SUBSCRIPTIONS_PAGE_LIMIT)
                .await
            {
                Ok(page) => {
                    rows.extend(page.subscriptions);
                    match page.next_offset {
                        Some(next) if next > offset => offset = next,
                        _ => break,
                    }
                }
                Err(err) if err.is_cancelled() => return Err(err),
                Err(BotLogicError::DataApi {
                    status_code: Some(429),
                    ..
                }) => {
                    fetch_ok = false;
                    rate_limited = true;
                    break;
                }
                Err(_) => {
                    fetch_ok = false;
                    break;
                }
            }
        }
        if rate_limited {
            warn!(
                observed,
                "Reference schedule notice refresh paused due to Data API 429 rate limit; will resume on next interval."
            );
            break;
        }
        if !fetch_ok {
            warn!(
                owner_user_id = owner,
                "Reference schedule notice observation is waiting; it will retry."
            );
            continue;
        }

        let owner_subs: &[&ChannelSubscriptionState] = subs_by_owner
            .get(&owner)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut region_rate_limited = false;
        for row in &rows {
            if !regions.contains_key(&row.source_id) {
                match api.get_region(&row.source_id).await {
                    Ok(r) => {
                        regions.insert(row.source_id.clone(), Some(r));
                    }
                    Err(err) if err.is_cancelled() => return Err(err),
                    Err(BotLogicError::DataApi {
                        status_code: Some(429),
                        ..
                    }) => {
                        region_rate_limited = true;
                        break;
                    }
                    Err(BotLogicError::DataApi {
                        classification, ..
                    }) if classification == "rate_limited" => {
                        region_rate_limited = true;
                        break;
                    }
                    Err(_) => {
                        // Cache None for this single pass so failing regions aren't hammered per-row,
                        // while still letting observe_reference_address clear confirmed notices or record
                        // line_missing notices without needing a region payload.
                        regions.insert(row.source_id.clone(), None);
                    }
                }
            }
            let publication = owner_subs
                .iter()
                .copied()
                .filter(|c| data_api_address_matches(c, row))
                .min_by_key(|c| {
                    let is_manual = c
                        .manual_group_key
                        .as_deref()
                        .is_some_and(|m| !m.trim().is_empty())
                        || c.is_all_groups_subscription;
                    (!c.enabled, is_manual, c.subscription_id.as_str())
                });
            let region_ref = regions.get(&row.source_id).and_then(Option::as_ref);
            let _ = observe_reference_address_inner(
                db_path,
                config,
                bot_id,
                owner,
                row,
                publication,
                region_ref,
                ports,
                Some(state),
                Some(owner_subs),
                Some(&mut cache.known_confirmed),
                now_utc,
            )
            .await?;
            observed += 1;
        }
        if region_rate_limited {
            warn!(
                observed,
                "Reference schedule notice refresh paused due to Data API 429 rate limit on region lookup; will resume on next interval."
            );
            break;
        }

        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    }

    Ok(observed)
}

/// Claims due fallback/missing-line notices (only after 24 continuous unconfirmed hours),
/// re-verifies fresh state from Data API, and delivers at most one notice per `(owner, address)`
/// per cooldown window (`ReferenceSchedules.cs:147-229`).
pub async fn deliver_reference_schedule_notices(
    db_path: &Path,
    config: &BotRuntimeConfig,
    bot_id: i64,
    ports: &BotPorts,
    state: Option<&StateHandle>,
    now_utc: DateTime<Utc>,
) -> BotResult<ReferenceNoticeDeliverySummary> {
    let mut summary = ReferenceNoticeDeliverySummary::default();
    if !config.bot.enabled || !config.data_api_configured() || bot_id <= 0 {
        return Ok(summary);
    }
    let Some(api) = ports.data_api.as_deref() else {
        return Ok(summary);
    };

    for _ in 0..MAX_DELIVERIES_PER_TICK {
        let Some(claim) = ports
            .data_api_store
            .claim_reference_schedule_notice(db_path, &config.data_api.base_url, bot_id, now_utc)
            .await?
        else {
            break;
        };
        summary.claimed += 1;
        let binding = &claim.notice.binding;

        let fresh_row = match api
            .get_subscription(binding.telegram_user_id, binding.user_subscription_id)
            .await
        {
            Ok(row)
                if (
                    row.source_id.as_str(),
                    row.settlement.as_str(),
                    row.street.as_str(),
                    row.building.as_str(),
                ) == (
                    binding.source_id.as_str(),
                    binding.settlement.as_str(),
                    binding.street.as_str(),
                    binding.building.as_str(),
                ) =>
            {
                Some(row)
            }
            Ok(_)
            | Err(BotLogicError::DataApi {
                status_code: Some(404),
                ..
            }) => None,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(BotLogicError::DataApi {
                status_code: Some(429),
                ..
            }) => {
                let _ = ports
                    .data_api_store
                    .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                    .await;
                summary.deferred += 1;
                warn!("Reference schedule owner notice delivery paused due to Data API 429; will retry.");
                break;
            }
            Err(_) => {
                let _ = ports
                    .data_api_store
                    .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                    .await;
                summary.deferred += 1;
                warn!("Reference schedule owner notice is waiting; it will retry.");
                continue;
            }
        };

        if !ports
            .data_api_store
            .is_reference_schedule_notice_current(db_path, &claim)
            .await?
        {
            continue;
        }

        let Some(row) = fresh_row.filter(|r| r.enabled && r.monitoring_active) else {
            ports
                .data_api_store
                .observe_reference_schedule(
                    db_path,
                    ObserveReferenceScheduleRequest {
                        api_base_url: config.data_api.base_url.clone(),
                        binding: binding.clone(),
                        reference_group: None,
                        now_utc,
                        cooldown: Duration::hours(24),
                        selected_line_id: None,
                        previous_line_count: 0,
                        line_selection_needs_confirmation: false,
                        selected_line_missing: false,
                    },
                )
                .await?;
            summary.cleared += 1;
            continue;
        };

        let lookup = to_legacy_publication_lookup(
            &row,
            Some(&claim.notice.group_key),
            claim.notice.line_id.as_deref(),
            true,
            claim.notice.previous_line_count,
            claim.notice.line_selection_needs_confirmation,
            now_utc,
        );

        if lookup.success && lookup.disposition == DtekAddressLookupDisposition::Normal {
            ports
                .data_api_store
                .observe_reference_schedule(
                    db_path,
                    ObserveReferenceScheduleRequest {
                        api_base_url: config.data_api.base_url.clone(),
                        binding: binding.clone(),
                        reference_group: None,
                        now_utc,
                        cooldown: Duration::hours(24),
                        selected_line_id: None,
                        previous_line_count: 0,
                        line_selection_needs_confirmation: false,
                        selected_line_missing: false,
                    },
                )
                .await?;
            summary.cleared += 1;
            continue;
        }

        let line_missing = selected_line_missing(&row, claim.notice.line_id.as_deref());
        let region = match api.get_region(&binding.source_id).await {
            Ok(r) => Some(r),
            Err(err) if err.is_cancelled() => return Err(err),
            Err(BotLogicError::DataApi {
                status_code: Some(429),
                ..
            }) => {
                let _ = ports
                    .data_api_store
                    .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                    .await;
                summary.deferred += 1;
                warn!("Reference schedule owner notice delivery paused due to Data API 429 on region lookup; will retry.");
                break;
            }
            Err(BotLogicError::DataApi {
                classification, ..
            }) if classification == "rate_limited" => {
                let _ = ports
                    .data_api_store
                    .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                    .await;
                summary.deferred += 1;
                warn!("Reference schedule owner notice delivery paused due to Data API 429 on region lookup; will retry.");
                break;
            }
            Err(_) if line_missing => None,
            Err(_) => {
                let _ = ports
                    .data_api_store
                    .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                    .await;
                summary.deferred += 1;
                continue;
            }
        };

        let reference_available = lookup.success
            && lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly
            && lookup.group_key.as_deref() == Some(claim.notice.group_key.as_str())
            && region
                .as_ref()
                .is_some_and(|r| has_reference_group_schedule(r, &claim.notice.group_key, config, now_utc));

        if (!line_missing && !reference_available)
            || !ports
                .data_api_store
                .is_reference_schedule_notice_current(db_path, &claim)
                .await?
        {
            let _ = ports
                .data_api_store
                .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                .await;
            summary.deferred += 1;
            continue;
        }

        if ports
            .telegram
            .is_private_recipient_blocked(&config.bot.bot_token, binding.telegram_user_id)
        {
            let _ = ports
                .data_api_store
                .complete_reference_schedule_notice(db_path, &claim, now_utc, false)
                .await;
            summary.blocked += 1;
            continue;
        }

        let address = [
            binding.settlement.as_str(),
            binding.street.as_str(),
            binding.building.as_str(),
        ]
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");

        let group_key = lookup
            .group_key
            .as_deref()
            .unwrap_or(&claim.notice.group_key);
        let notice_text = build_reference_schedule_notice_text(
            &address,
            group_key,
            claim.notice.line_id.as_deref(),
            line_missing,
            reference_available,
            lookup.requires_line_selection,
        );

        let owner_chat = binding.telegram_user_id.to_string();
        let disable_notification =
            state.is_some_and(|s| s.is_quiet_chat(&owner_chat, now_utc));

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
            .await;

        let delivered = match result {
            Ok(res) => res.success,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(_) => false,
        };

        let _ = ports
            .data_api_store
            .complete_reference_schedule_notice(db_path, &claim, now_utc, delivered)
            .await;

        if delivered {
            summary.delivered += 1;
            info!(
                owner_user_id = binding.telegram_user_id,
                source_id = %binding.source_id,
                line_missing,
                "Reference schedule owner notice delivered."
            );
        } else {
            summary.deferred += 1;
        }
    }

    Ok(summary)
}
