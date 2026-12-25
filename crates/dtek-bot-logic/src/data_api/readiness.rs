//! Data API publication readiness evaluation, per-binding cutover activation,
//! immediate activation of newly created publications, and bounded readiness loop ticks.
//!
//! Ported from `TelegramChannelOutageBotHostedService.DataApiReadiness.cs`,
//! `.DataApiRouting.cs`, and `.DataApiBootstrap.cs`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};
use tracing::{info, warn};

use dtek_core::display::{DayCaptionBuildResult, ScheduleCaptionBuilder};
use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingParity, BotDataApiBootstrapPhase, BotPersistentState,
    ChannelSubscriptionState, DayMessageState, DtekAddressLookupDisposition,
    DtekDataApiRegionSchedule, DtekDataApiSubscription,
};
use dtek_core::regions::source_id_for_region;

use crate::data_api::adapter::{
    resolve_target_day_epochs, to_legacy_lookup, with_address_schedule,
};
use crate::data_api::reference::usable_reference_schedule;
use crate::data_api::routing::{
    canonical_data_api_url, data_api_address_matches, data_api_cutover_binding_matches,
    data_api_enabled, data_api_publication_fingerprint, is_data_api_personal_address,
    is_data_api_publication_active, needs_binding_readiness, resolve_binding_address,
    uses_data_api, DataApiRoutingState,
};
use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::data_api_settlement;
use crate::outage_text::{
    build_advance_no_outages_notification_hash, build_manual_group_label,
    build_outage_info_change_key, has_outage_info_changed, is_no_outages_notice_content_hash,
    is_obsolete_group_error, is_placeholder_scraper_error, is_source_sync_error,
    normalize_outage_info_text, resolve_publish_day_label,
};
use crate::parsing::sanitize_for_telegram_html;
use crate::ports::{
    BotPorts, BotRuntimeConfig, DataApiPort, DataApiStateStorePort, SendLane, SendTextRequest,
};
use crate::publication::interactive_sync_target;
use crate::publication::source_sync::is_group_obsolete_in_fact_and_preset;
use crate::state::{DataApiCacheUpdate, StateCommand, StateHandle};

/// Cached legacy collector regional schedule observation used as parity evidence for
/// intentionally unpublished all-clear days (`DataApi.cs:20`).
#[derive(Debug, Clone)]
pub struct LegacyRegionObservation {
    pub observed_at_utc: DateTime<Utc>,
    pub source_url: String,
    pub schedule: Value,
}

/// Safe, stable parity readiness evaluation outcome (`DataApiReadiness.cs:11-20`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiPublicationReadiness {
    pub ready: bool,
    pub reason: String,
    pub parity: BotDataApiBindingParity,
}

impl DataApiPublicationReadiness {
    fn not_ready(reason: &str) -> Self {
        Self {
            ready: false,
            reason: reason.to_string(),
            parity: BotDataApiBindingParity::default(),
        }
    }
}

/// Persistent mutable state carried across background `run_readiness_loop_tick` calls.
#[derive(Debug, Clone, Default)]
pub struct ReadinessLoopState {
    pub cursor: usize,
    pub legacy_regions: HashMap<String, LegacyRegionObservation>,
}

/// Telemetry summary returned by one `run_readiness_loop_tick` pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadinessTickSummary {
    pub diagnostics: HashMap<String, usize>,
    pub personal_activated: usize,
    pub regional_activated: usize,
    pub bootstrap_activated: bool,
}

/// Returns `true` when `row` has at least one legacy source-unavailable sync error and no
/// non-source errors (`DtekDataApiOperatorApprovalCommand.cs:138-146`).
#[must_use]
pub fn has_only_legacy_source_errors(row: &ChannelSubscriptionState) -> bool {
    let last_is_source = is_source_sync_error(row.last_sync_error.as_deref());
    let notified_is_source = is_source_sync_error(row.last_owner_notified_sync_error.as_deref());
    let last_ok = row
        .last_sync_error
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
        || last_is_source;
    let notified_ok = row
        .last_owner_notified_sync_error
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
        || notified_is_source;
    (last_is_source || notified_is_source) && last_ok && notified_ok
}

/// Evaluates whether `local` has proven schedule/outage parity with Data API `region` and
/// optional `personal` address state (`DataApiReadiness.cs:26-146`).
#[must_use]
pub fn evaluate_publication_readiness(
    local: &ChannelSubscriptionState,
    region: &DtekDataApiRegionSchedule,
    personal: Option<&DtekDataApiSubscription>,
    config: &BotRuntimeConfig,
    routing: &DataApiRoutingState,
    legacy_region: Option<&LegacyRegionObservation>,
    now_utc: DateTime<Utc>,
) -> DataApiPublicationReadiness {
    if source_id_for_region(&local.region_id) != Some(region.source_id.as_str()) {
        return DataApiPublicationReadiness::not_ready("region_mismatch");
    }
    if region.is_stale {
        return DataApiPublicationReadiness::not_ready("region_stale");
    }

    let placeholder_scraper_err = is_placeholder_scraper_error(local.last_sync_error.as_deref())
        && local
            .last_owner_notified_sync_error
            .as_deref()
            .is_none_or(|e| {
                e.trim().is_empty()
                    || is_source_sync_error(Some(e))
                    || is_placeholder_scraper_error(Some(e))
            });
    let only_legacy_source = has_only_legacy_source_errors(local) || placeholder_scraper_err;
    let mut source_recovery = only_legacy_source;
    let has_any_sync_error = local
        .last_sync_error
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || local
            .last_owner_notified_sync_error
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    if has_any_sync_error && !source_recovery {
        return DataApiPublicationReadiness::not_ready("legacy_sync_error");
    }

    let mut group: Option<String> = local
        .manual_group_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut outage: Option<String> = None;
    let reference = usable_reference_schedule(local, personal, now_utc);
    let mut parity = BotDataApiBindingParity::default();
    let mut effective_region = region.clone();

    if is_data_api_personal_address(config, routing, local) {
        let Some(personal) = personal else {
            return DataApiPublicationReadiness::not_ready("personal_unavailable");
        };
        if !personal.enabled || !personal.monitoring_active {
            return DataApiPublicationReadiness::not_ready("personal_paused");
        }
        if !data_api_address_matches(local, personal) {
            return DataApiPublicationReadiness::not_ready("address_mismatch");
        }
        if reference.is_none()
            && personal
                .data_status
                .as_ref()
                .is_some_and(|s| s.status == "retained")
        {
            return DataApiPublicationReadiness::not_ready("address_retained");
        }
        if reference.is_none()
            && (personal.is_stale || !personal.state.as_ref().is_some_and(Value::is_object))
        {
            return DataApiPublicationReadiness::not_ready(
                if personal.schedule_fallback.is_none() {
                    "address_waiting"
                } else {
                    "reference_only"
                },
            );
        }

        let lookup = match &reference {
            Some(r) => r.clone(),
            None => to_legacy_lookup(
                personal,
                local.group_key.as_deref(),
                Some(&local.selected_line_id),
                local.last_confirmed_line_count,
                local.line_selection_needs_confirmation,
                now_utc,
            ),
        };

        if reference.is_none() && lookup.disposition != DtekAddressLookupDisposition::Normal {
            let reason = match lookup.disposition {
                DtekAddressLookupDisposition::Retained => "address_retained",
                DtekAddressLookupDisposition::ReferenceOnly => "reference_only",
                DtekAddressLookupDisposition::EmergencyWithoutSchedule => {
                    "emergency_without_schedule"
                }
                _ => "address_waiting",
            };
            return DataApiPublicationReadiness::not_ready(reason);
        }
        if !lookup.success {
            return DataApiPublicationReadiness::not_ready("address_incompatible");
        }

        effective_region = with_address_schedule(&effective_region, personal, &lookup, now_utc);
        let live_data_api_current = reference.is_none()
            && personal
                .data_status
                .as_ref()
                .is_some_and(|s| s.status == "current")
            && !personal.is_stale
            && personal.state.as_ref().is_some_and(Value::is_object);
        // When legacy scraping does not exist in this Rust binary (`Direct DTEK browser scraping
        // is not implemented`), allow cutover recovery whenever Data API returned a valid lookup.
        source_recovery = source_recovery && (live_data_api_current || placeholder_scraper_err);
        if !source_recovery && only_legacy_source {
            return DataApiPublicationReadiness::not_ready("legacy_sync_error");
        }

        if group.is_none() {
            let group_matched = local
                .group_key
                .as_deref()
                .zip(lookup.group_key.as_deref())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
            parity.group_matched = Some(group_matched);
            if !group_matched && !source_recovery {
                return DataApiPublicationReadiness {
                    ready: false,
                    reason: "group_mismatch".to_string(),
                    parity,
                };
            }

            let outage_matched = if reference.is_some() {
                None
            } else {
                let current_change_key = build_outage_info_change_key(
                    lookup.outage_sub_type.as_deref(),
                    lookup.outage_end_date.as_deref(),
                );
                let prev_norm = normalize_outage_info_text(local.last_outage_info_text.as_deref());
                let curr_norm = normalize_outage_info_text(lookup.outage_info.as_deref());
                Some(!has_outage_info_changed(
                    local.last_outage_info_change_key.as_deref(),
                    current_change_key.as_deref(),
                    prev_norm.as_deref(),
                    curr_norm.as_deref(),
                ))
            };
            parity.outage_matched = outage_matched;
            if reference.is_none() && outage_matched != Some(true) && !source_recovery {
                return DataApiPublicationReadiness {
                    ready: false,
                    reason: "outage_mismatch".to_string(),
                    parity,
                };
            }

            group = lookup.group_key.clone();
            outage = if reference.is_none() {
                lookup.outage_info.clone()
            } else {
                normalize_outage_info_text(local.last_outage_info_text.as_deref())
            };
        }
    }

    if !local.is_all_groups_subscription && group.as_deref().is_none_or(|g| g.trim().is_empty()) {
        parity.group_matched = Some(false);
        return DataApiPublicationReadiness {
            ready: false,
            reason: "group_missing".to_string(),
            parity,
        };
    }

    let schedule = json!({
        "fact": effective_region.fact,
        "preset": effective_region.preset,
    });
    let zone = config.time_zone();
    let mut days = resolve_target_day_epochs(&schedule, zone, now_utc);
    if source_recovery
        && !days
            .iter()
            .any(|&epoch| resolve_publish_day_label(epoch, zone, now_utc) == Some("На сьогодні"))
    {
        return DataApiPublicationReadiness {
            ready: false,
            reason: "schedule_days_missing".to_string(),
            parity,
        };
    }

    let mut failure: Option<&'static str> = None;
    for expected_day in expected_publication_days(local, config, legacy_region, zone, now_utc) {
        if days.contains(&expected_day) {
            continue;
        }
        let present_in_fact = effective_region
            .fact
            .get("data")
            .and_then(Value::as_object)
            .is_some_and(|data| data.contains_key(&expected_day.to_string()));
        if present_in_fact {
            days.push(expected_day);
            continue;
        }
        failure = Some("day_coverage_mismatch");
        if resolve_publish_day_label(expected_day, zone, now_utc) == Some("На сьогодні") {
            parity.today_matched = Some(false);
        } else {
            parity.tomorrow_matched = Some(false);
        }
    }

    if days.is_empty() {
        return DataApiPublicationReadiness {
            ready: false,
            reason: failure.unwrap_or("schedule_days_missing").to_string(),
            parity,
        };
    }

    if local.day_messages.values().any(|day| {
        day.pending_publish_operation_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
            || day.pending_publish_registered_at_utc.is_some()
    }) {
        return DataApiPublicationReadiness {
            ready: false,
            reason: "publication_pending".to_string(),
            parity,
        };
    }

    // Day availability is regional, but the delivered signature covers only visible groups.
    let filtered = crate::publication::publish::regional_selection(local, &schedule);
    let group_str = group.as_deref().unwrap_or("");
    for epoch in days {
        let existing = local
            .day_messages
            .values()
            .find(|day| day.day_epoch == epoch);
        let caption = if local.is_all_groups_subscription {
            ScheduleCaptionBuilder::build_all_groups(
                filtered.as_ref().map_or(&schedule, |(root, _)| root),
                epoch,
                None,
                &local.address_label,
                zone,
                local.post_appearance_settings.as_ref(),
            )
        } else {
            ScheduleCaptionBuilder::build(
                &schedule,
                group_str,
                epoch,
                None,
                &local.address_label,
                local.group_label.as_deref(),
                if local.notify_on_outage_info_changes {
                    outage.as_deref()
                } else {
                    None
                },
                zone,
                local.post_appearance_settings.as_ref(),
            )
        };

        let mut matches = caption.has_schedule_data;
        let mut day_failure = if matches {
            "publication_mismatch"
        } else {
            "schedule_missing"
        };

        let day_label = resolve_publish_day_label(epoch, zone, now_utc);
        if !source_recovery
            && matches
            && config.bot.skip_publish_when_no_outages
            && !local.is_all_groups_subscription
            && caption.confirms_no_outages()
            && day_label == Some("На завтра")
            && ScheduleCaptionBuilder::any_group_has_outages_for_day(&schedule, epoch)
            && (existing.is_none()
                || existing
                    .is_some_and(|e| is_no_outages_notice_content_hash(Some(&e.content_hash))))
            && existing.and_then(|e| e.advance_no_outages_notification_hash.as_deref())
                != Some(
                    build_advance_no_outages_notification_hash(&caption.schedule_signature)
                        .as_str(),
                )
        {
            matches = false;
            day_failure = "no_outages_notice_pending";
        } else if matches && !source_recovery {
            let hash_or_summary_matches = existing.is_some_and(|ex| {
                is_schedule_hash_equivalent(
                    resolve_schedule_hash(ex),
                    &caption.schedule_signature,
                    &caption.legacy_schedule_signature,
                ) || (!local.is_all_groups_subscription
                    && !ex.schedule_slots_summary.trim().is_empty()
                    && ex.schedule_slots_summary.trim() == caption.schedule_slots_summary.trim())
            });
            matches = hash_or_summary_matches
                || is_intentionally_unpublished_day_ready(&UnpublishedDayCheck {
                    local,
                    schedule: &schedule,
                    group: group.as_deref(),
                    caption: &caption,
                    epoch,
                    existing,
                    zone,
                    config,
                    legacy_region,
                    now_utc,
                });
        }

        match day_label {
            Some("На сьогодні") => {
                parity.today_matched = if source_recovery && matches {
                    None
                } else {
                    Some(matches)
                };
            }
            Some("На завтра") => {
                parity.tomorrow_matched = if source_recovery && matches {
                    None
                } else {
                    Some(matches)
                };
            }
            _ => {}
        }

        if !matches && failure.is_none() {
            failure = Some(day_failure);
        }
    }

    let reason = match failure {
        Some(f) => f,
        None if source_recovery => "legacy_source_recovered",
        None if reference.is_none() => "ready",
        None => "reference_schedule",
    };

    DataApiPublicationReadiness {
        ready: failure.is_none(),
        reason: reason.to_string(),
        parity,
    }
}

/// Activates newly created Data API personal address publications (`day_messages.is_empty()` and
/// `created_at_utc >= checkpoint.registered_at_utc`) immediately without waiting for legacy
/// migration parity (`DataApiRouting.cs:101-148`).
pub async fn try_activate_new_publications(
    db_path: &Path,
    config: &BotRuntimeConfig,
    routing: &mut DataApiRoutingState,
    subscriptions: &[ChannelSubscriptionState],
    data_api_store: &dyn DataApiStateStorePort,
    state_handle: Option<&StateHandle>,
    now_utc: DateTime<Utc>,
) -> BotResult<usize> {
    if !data_api_enabled(config, routing) || !config.data_api.automatic_bootstrap {
        return Ok(0);
    }
    let Some(checkpoint) = routing.checkpoint.clone() else {
        return Ok(0);
    };
    let Some(registered_at) = checkpoint.registered_at_utc else {
        return Ok(0);
    };
    if checkpoint.phase == BotDataApiBootstrapPhase::Pending || checkpoint.bot_id != routing.bot_id
    {
        return Ok(0);
    }
    let Ok(cfg_url) = canonical_data_api_url(&config.data_api.base_url) else {
        return Ok(0);
    };
    if canonical_data_api_url(&checkpoint.api_base_url)
        .ok()
        .as_deref()
        != Some(cfg_url.as_str())
    {
        return Ok(0);
    }

    routing.saved_bindings = data_api_store
        .get_bindings(db_path, checkpoint.bot_id)
        .await?;

    let is_new_publication = |row: &ChannelSubscriptionState, r: &DataApiRoutingState| {
        row.enabled
            && is_data_api_personal_address(config, r, row)
            && row.created_at_utc >= registered_at
            && row.created_at_utc <= now_utc + Duration::seconds(30)
            && row.day_messages.is_empty()
    };

    let mut activated_count = 0usize;
    for local in subscriptions {
        if !is_new_publication(local, routing)
            || is_data_api_publication_active(config, routing, local, now_utc)
        {
            continue;
        }
        let Some(binding) = routing.find_saved_binding(&local.subscription_id).cloned() else {
            continue;
        };
        if binding.bot_id != checkpoint.bot_id
            || binding.telegram_user_id != local.owner_user_id
            || binding.user_subscription_id <= 0
            || binding.mapping_generation.trim().is_empty()
            || source_id_for_region(&local.region_id) != Some(binding.source_id.as_str())
            || data_api_settlement(&local.region_id, &local.city) != binding.settlement
            || local.street != binding.street
            || local.house != binding.building
        {
            continue;
        }

        let fingerprint = data_api_publication_fingerprint(local);
        let saved_ok = match data_api_store
            .save_binding_readiness(
                db_path,
                &checkpoint.api_base_url,
                &binding,
                &fingerprint,
                true,
                "new_publication",
                &BotDataApiBindingParity::default(),
                now_utc,
            )
            .await
        {
            Ok(ok) => ok,
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(err) => {
                warn!(
                    subscription_id = %local.subscription_id,
                    error = %err,
                    "Failed to save readiness for new publication."
                );
                continue;
            }
        };
        if !saved_ok {
            continue;
        }

        let binding_still_current = routing
            .find_saved_binding(&local.subscription_id)
            .is_some_and(|current| data_api_cutover_binding_matches(&binding, current));
        if !is_new_publication(local, routing)
            || fingerprint != data_api_publication_fingerprint(local)
            || !binding_still_current
        {
            continue;
        }

        match data_api_store
            .activate_binding(db_path, &checkpoint, &binding, &fingerprint, now_utc)
            .await
        {
            Ok(Some(activated)) => {
                routing.remember_binding_cutover(activated.clone());
                activated_count += 1;
                if let Some(handle) = state_handle {
                    handle.post(StateCommand::UpdateDataApiCache(Box::new(
                        DataApiCacheUpdate {
                            saved_binding_upsert: Some(binding.clone()),
                            cutover_upsert: Some(activated),
                            ..DataApiCacheUpdate::default()
                        },
                    )))?;
                }
            }
            Ok(None) => {}
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(err) => {
                warn!(
                    subscription_id = %local.subscription_id,
                    error = %err,
                    "Failed to activate central collection for new publication."
                );
            }
        }
    }

    Ok(activated_count)
}

/// Runs one bounded background readiness pass: fetches pending personal address states and
/// regional schedules from Data API, evaluates parity, persists readiness/cutovers and
/// regional activations, and promotes the global bootstrap checkpoint to `Active` once every
/// active publication and fence region is ready (`DataApiBootstrap.cs:254-439`).
///
/// Never holds any lock across `.await`; reads immutable snapshots via `state_handle`.
pub async fn run_readiness_loop_tick(
    db_path: &Path,
    config: &BotRuntimeConfig,
    routing: &mut DataApiRoutingState,
    loop_state: &mut ReadinessLoopState,
    ports: &BotPorts,
    state_handle: &StateHandle,
    now_utc: DateTime<Utc>,
) -> BotResult<ReadinessTickSummary> {
    let mut summary = ReadinessTickSummary::default();
    if !config.bot.enabled
        || !config.data_api.enabled
        || !config.data_api.automatic_bootstrap
        || !routing.is_registration_ready(config)
    {
        return Ok(summary);
    }
    let Some(data_api) = ports.data_api.as_deref() else {
        return Ok(summary);
    };
    let data_api_store = ports.data_api_store.as_ref();

    let Some(mut checkpoint) = routing.checkpoint.clone() else {
        return Ok(summary);
    };
    let enabled_snapshot = state_handle.enabled_subscriptions_snapshot();
    if routing.is_schedules_active(config)
        && !needs_binding_readiness(config, routing, &enabled_snapshot, now_utc)
    {
        return Ok(summary);
    }

    let mut ordered_personal: Vec<ChannelSubscriptionState> = enabled_snapshot
        .iter()
        .filter(|row| {
            is_data_api_personal_address(config, routing, row)
                && !is_data_api_publication_active(config, routing, row, now_utc)
        })
        .cloned()
        .collect();
    ordered_personal.sort_by(|a, b| a.subscription_id.cmp(&b.subscription_id));

    let start = if ordered_personal.is_empty() {
        0
    } else {
        loop_state.cursor % ordered_personal.len()
    };
    let mut candidates: Vec<ChannelSubscriptionState> = ordered_personal
        .iter()
        .skip(start)
        .chain(ordered_personal.iter().take(start))
        .take(100)
        .cloned()
        .collect();
    for row in &enabled_snapshot {
        if uses_data_api(config, routing, &row.region_id)
            && !is_data_api_personal_address(config, routing, row)
            && !is_data_api_publication_active(config, routing, row, now_utc)
        {
            candidates.push(row.clone());
        }
    }

    type OwnerRowsEntry = Result<Vec<DtekDataApiSubscription>, (String, Option<u16>)>;

    let mut regions: HashMap<String, DtekDataApiRegionSchedule> = HashMap::new();
    let mut region_failures: HashMap<String, String> = HashMap::new();
    let mut owner_rows_cache: HashMap<i64, OwnerRowsEntry> = HashMap::new();
    let mut personal_map: HashMap<String, DtekDataApiSubscription> = HashMap::new();
    let mut inactive: HashSet<String> = HashSet::new();
    let mut failures: HashMap<String, String> = HashMap::new();
    let mut fingerprints = HashMap::new();
    let mut bindings: HashMap<String, BotDataApiBinding> = HashMap::new();

    for local in &candidates {
        let advance_cursor = |cursor: &mut usize| {
            if let Some(pos) = ordered_personal
                .iter()
                .position(|p| p.subscription_id == local.subscription_id)
            {
                *cursor = (pos + 1) % ordered_personal.len();
            }
        };
        if is_data_api_publication_active(config, routing, local, now_utc) {
            advance_cursor(&mut loop_state.cursor);
            continue;
        }
        fingerprints.insert(
            local.subscription_id.clone(),
            (
                data_api_publication_fingerprint(local),
                local
                    .manual_group_key
                    .as_ref()
                    .map(|_| interactive_sync_target(local)),
            ),
        );
        if let Some(binding) = routing.find_saved_binding(&local.subscription_id).cloned() {
            bindings.insert(local.subscription_id.clone(), binding);
        }
        let Some(source_id) = source_id_for_region(&local.region_id) else {
            advance_cursor(&mut loop_state.cursor);
            continue;
        };

        if is_data_api_personal_address(config, routing, local) {
            let owner_id = local.owner_user_id;
            if let std::collections::hash_map::Entry::Vacant(slot) =
                owner_rows_cache.entry(owner_id)
            {
                let fetched = fetch_all_owner_subscriptions(data_api, owner_id).await;
                match fetched {
                    Ok(rows) => {
                        slot.insert(Ok(rows));
                    }
                    Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                    Err(err) => {
                        let status = match &err {
                            BotLogicError::DataApi { status_code, .. } => *status_code,
                            _ => None,
                        };
                        let raw_class = match &err {
                            BotLogicError::DataApi { classification, .. } => classification.clone(),
                            _ => classify_readiness_failure(&err).to_string(),
                        };
                        if raw_class == "rate_limited" {
                            failures.insert(
                                local.subscription_id.clone(),
                                classify_readiness_failure(&err).to_string(),
                            );
                            break;
                        }
                        slot.insert(Err((raw_class, status)));
                    }
                }
            }

            match owner_rows_cache.get(&owner_id) {
                Some(Ok(rows)) => match resolve_binding_address(routing, local, rows) {
                    None => {
                        if bindings.contains_key(&local.subscription_id) {
                            inactive.insert(local.subscription_id.clone());
                            failures.insert(
                                local.subscription_id.clone(),
                                "personal_deleted".to_string(),
                            );
                        } else {
                            failures.insert(
                                local.subscription_id.clone(),
                                "binding_missing".to_string(),
                            );
                        }
                        advance_cursor(&mut loop_state.cursor);
                        continue;
                    }
                    Some(addr) if !addr.enabled || !addr.monitoring_active => {
                        inactive.insert(local.subscription_id.clone());
                        failures
                            .insert(local.subscription_id.clone(), "personal_paused".to_string());
                        advance_cursor(&mut loop_state.cursor);
                        continue;
                    }
                    Some(addr) => {
                        personal_map.insert(local.subscription_id.clone(), addr.clone());
                    }
                },
                Some(Err((raw_class, status))) => {
                    if *status == Some(403)
                        && raw_class == "user_disabled"
                        && bindings.contains_key(&local.subscription_id)
                    {
                        inactive.insert(local.subscription_id.clone());
                        failures
                            .insert(local.subscription_id.clone(), "owner_disabled".to_string());
                    } else {
                        let mapped = classify_raw_readiness_error(raw_class, *status);
                        failures.insert(local.subscription_id.clone(), mapped.to_string());
                    }
                    advance_cursor(&mut loop_state.cursor);
                    continue;
                }
                None => {
                    advance_cursor(&mut loop_state.cursor);
                    continue;
                }
            }
        }

        let region_key = local.region_id.to_ascii_lowercase();
        if !regions.contains_key(&region_key) && !region_failures.contains_key(&region_key) {
            match data_api.get_region(source_id).await {
                Ok(region) => {
                    regions.insert(region_key, region);
                }
                Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                Err(err) => {
                    let is_rate_limited = matches!(
                        &err,
                        BotLogicError::DataApi { classification, .. } if classification == "rate_limited"
                    );
                    region_failures
                        .insert(region_key, classify_readiness_failure(&err).to_string());
                    if is_rate_limited {
                        break;
                    }
                }
            }
        }
        advance_cursor(&mut loop_state.cursor);
    }

    let latest_state = state_handle.snapshot();
    let latest_enabled: Vec<ChannelSubscriptionState> = latest_state
        .subscriptions
        .values()
        .filter(|row| {
            row.enabled
                && uses_data_api(config, routing, &row.region_id)
                && !crate::state::is_subscription_recipient_blocked_in_state(&latest_state, row, 0)
        })
        .cloned()
        .collect();

    let mut regional_activations: Vec<(String, String)> = Vec::new();
    let mut all_ready = true;

    for local in &latest_enabled {
        if is_data_api_publication_active(config, routing, local, now_utc) {
            continue;
        }
        let Some((fingerprint, manual_target)) = fingerprints.get(&local.subscription_id) else {
            all_ready = false;
            continue;
        };
        if *fingerprint != data_api_publication_fingerprint(local)
            || manual_target
                .as_ref()
                .is_some_and(|target| *target != interactive_sync_target(local))
        {
            state_handle.obsolete_groups.reset(&local.subscription_id);
            all_ready = false;
            continue;
        }

        let region_key = local.region_id.to_ascii_lowercase();
        // Auto-migrate address subscriptions whose manual_group_key no longer exists in the
        // region's live Data API schedule (e.g., old Kyiv/Dnipro *.2 manual overrides).
        if let (Some(target), Some(manual)) = (
            manual_target.as_deref(),
            local
                .manual_group_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            let has_address = !local.street.trim().is_empty() || !local.house.trim().is_empty();
            let tz = config.time_zone();
            let missing = regions.get(&region_key).is_some_and(|region| {
                !region.is_stale
                    && source_id_for_region(&local.region_id) == Some(region.source_id.as_str())
                    && is_group_obsolete_in_fact_and_preset(
                        &region.fact,
                        Some(&region.preset),
                        manual,
                        dtek_core::time::local_day_epoch(now_utc.with_timezone(&tz).date_naive(), tz),
                    )
            });
            if !missing || failures.contains_key(&local.subscription_id) {
                state_handle.obsolete_groups.reset(&local.subscription_id);
            } else if has_address {
                if !state_handle
                    .obsolete_groups
                    .confirm(&local.subscription_id, target, now_utc)
                    || state_handle
                        .latest_subscription_for_publish(&local.subscription_id)
                        .is_none_or(|current| {
                            !current.enabled || interactive_sync_target(&current) != target
                        })
                {
                    all_ready = false;
                    continue;
                }
                state_handle.post(StateCommand::ClearObsoleteManualGroup {
                    subscription_id: local.subscription_id.clone(),
                    expected_target: target.to_owned(),
                    updated_at_utc: now_utc,
                })?;
                if local.owner_user_id > 0 {
                    let owner_chat = local.owner_user_id.to_string();
                    let region_name = config.region_display_name(&local.region_id);
                    let old_label = build_manual_group_label(manual);
                    let text = format!(
                        "ℹ️ Оператор оновив схему черг у регіоні {}, тому вручну задана {} більше не існує в графіку.\n\nДля адреси {} ({}) автоматично увімкнено автовизначення черги за адресою.",
                        sanitize_for_telegram_html(&region_name),
                        sanitize_for_telegram_html(&old_label),
                        sanitize_for_telegram_html(&local.address_label),
                        sanitize_for_telegram_html(&local.channel_display_name),
                    );
                    let _ = ports
                        .telegram
                        .send_text(
                            &config.bot.bot_token,
                            SendTextRequest {
                                chat_id: owner_chat.clone(),
                                text,
                                lane: SendLane::Background,
                                remove_reply_keyboard: false,
                                reply_to_message_id: None,
                                message_thread_id: None,
                                disable_notification: state_handle
                                    .is_quiet_chat(&owner_chat, now_utc),
                            },
                        )
                        .await;
                }
                all_ready = false;
                continue;
            }
        }

        if is_obsolete_group_error(local.last_sync_error.as_deref()) {
            inactive.insert(local.subscription_id.clone());
            continue;
        }

        let mut readiness = if let Some(failure) = failures.get(&local.subscription_id) {
            DataApiPublicationReadiness::not_ready(failure)
        } else if let Some(region_failure) = region_failures.get(&region_key) {
            DataApiPublicationReadiness::not_ready(region_failure)
        } else if let Some(region) = regions.get(&region_key) {
            let legacy_obs = loop_state
                .legacy_regions
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&local.region_id))
                .map(|(_, v)| v);
            evaluate_publication_readiness(
                local,
                region,
                personal_map.get(&local.subscription_id),
                config,
                routing,
                legacy_obs,
                now_utc,
            )
        } else {
            DataApiPublicationReadiness::not_ready("region_pending")
        };

        if readiness.ready && readiness.reason != "legacy_source_recovered" {
            if let Some(source_state) = latest_state.source_sync_regions.get(&local.region_id) {
                if !source_state.pending_alerts.is_empty() {
                    readiness.ready = false;
                    readiness.reason = "source_alert_pending".to_string();
                } else if source_state
                    .failing_subscription_ids
                    .contains(&local.subscription_id)
                {
                    readiness.ready = false;
                    readiness.reason = "source_unavailable".to_string();
                }
            }
        }

        *summary
            .diagnostics
            .entry(readiness.reason.clone())
            .or_insert(0) += 1;

        if is_data_api_personal_address(config, routing, local) {
            let expected_binding = bindings.get(&local.subscription_id);
            let current_binding = routing.find_saved_binding(&local.subscription_id);
            let Some((expected_binding, current_binding)) = expected_binding.zip(current_binding)
            else {
                all_ready = false;
                continue;
            };
            if !data_api_cutover_binding_matches(expected_binding, current_binding) {
                all_ready = false;
                continue;
            }
            let saved = data_api_store
                .save_binding_readiness(
                    db_path,
                    &config.data_api.base_url,
                    expected_binding,
                    fingerprint,
                    readiness.ready,
                    &readiness.reason,
                    &readiness.parity,
                    now_utc,
                )
                .await?;
            if !saved {
                all_ready = false;
                continue;
            }
            if readiness.ready {
                let activated = data_api_store
                    .activate_binding(db_path, &checkpoint, expected_binding, fingerprint, now_utc)
                    .await?;
                if let Some(cutover) = activated {
                    routing.remember_binding_cutover(cutover.clone());
                    state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
                        DataApiCacheUpdate {
                            cutover_upsert: Some(cutover),
                            ..DataApiCacheUpdate::default()
                        },
                    )))?;
                    summary.personal_activated += 1;
                    if !is_data_api_publication_active(config, routing, local, now_utc) {
                        all_ready = false;
                    }
                } else {
                    all_ready = false;
                }
            } else if !inactive.contains(&local.subscription_id) {
                all_ready = false;
            }
        } else if !readiness.ready {
            all_ready = false;
        } else {
            regional_activations.push((local.subscription_id.clone(), fingerprint.clone()));
        }
    }

    if !regional_activations.is_empty() {
        for (sub_id, fp) in &regional_activations {
            data_api_store
                .save_regional_activation(
                    db_path,
                    &config.data_api.base_url,
                    routing.bot_id,
                    sub_id,
                    fp,
                )
                .await?;
            routing
                .regional_activations
                .insert(sub_id.clone(), fp.clone());
            state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
                DataApiCacheUpdate {
                    regional_activation: Some((sub_id.clone(), fp.clone())),
                    ..DataApiCacheUpdate::default()
                },
            )))?;
            summary.regional_activated += 1;
        }
        info!(
            count = summary.regional_activated,
            "API regional publications activated after parity."
        );
    }

    if !all_ready {
        return Ok(summary);
    }

    let mut fence_regions: HashSet<String> = HashSet::new();
    for row in &latest_enabled {
        if !inactive.contains(&row.subscription_id) {
            fence_regions.insert(row.region_id.clone());
        }
    }
    for region_id in &fence_regions {
        if !is_fence_region_healthy(&latest_state, region_id) {
            return Ok(summary);
        }
    }

    if checkpoint.phase != BotDataApiBootstrapPhase::Active {
        checkpoint.phase = BotDataApiBootstrapPhase::Active;
        checkpoint.activated_at_utc = Some(now_utc);
        data_api_store.save_bootstrap(db_path, &checkpoint).await?;
        routing.checkpoint = Some(checkpoint.clone());
        state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
            DataApiCacheUpdate {
                checkpoint: Some(checkpoint),
                ..DataApiCacheUpdate::default()
            },
        )))?;
        summary.bootstrap_activated = true;
        info!("API schedules are ready; bootstrap checkpoint promoted to Active.");
    }

    Ok(summary)
}

/// Returns `true` when `region_id` has no active legacy source outage or pending source alerts
/// (`DataApiBootstrap.cs:443-447`).
#[must_use]
pub fn is_fence_region_healthy(state: &BotPersistentState, region_id: &str) -> bool {
    let Some(source_state) = state.source_sync_regions.get(region_id) else {
        return true;
    };
    !source_state.is_unavailable && source_state.pending_alerts.is_empty()
}

/// Classifies an error encountered during readiness assessment (`DataApiBootstrap.cs:449-458`).
#[must_use]
pub fn classify_readiness_failure(error: &BotLogicError) -> &'static str {
    match error {
        BotLogicError::DataApi {
            classification,
            status_code,
            ..
        } => classify_raw_readiness_error(classification, *status_code),
        _ => "api_unavailable",
    }
}

fn classify_raw_readiness_error(classification: &str, status_code: Option<u16>) -> &'static str {
    if status_code == Some(401) {
        return "api_unauthorized";
    }
    if status_code == Some(403) {
        return "api_forbidden";
    }
    match classification {
        "schedule_pending" | "snapshot_pending" | "source_unavailable" => "region_pending",
        "rate_limited" => "api_rate_limited",
        "transport_error" | "timeout" | "server_error" => "api_unavailable",
        _ => "api_response_invalid",
    }
}

async fn fetch_all_owner_subscriptions(
    data_api: &dyn DataApiPort,
    owner_id: i64,
) -> BotResult<Vec<DtekDataApiSubscription>> {
    let mut rows = Vec::new();
    let mut offset = 0i32;
    loop {
        let page = data_api.get_subscriptions(owner_id, offset, 100).await?;
        if !page.user.enabled {
            return Err(BotLogicError::DataApi {
                classification: "user_disabled".to_string(),
                status_code: Some(403),
                retry_after_secs: None,
                message: "User is disabled.".to_string(),
            });
        }
        rows.extend(page.subscriptions);
        let Some(next) = page.next_offset else {
            break;
        };
        if next <= offset || next > 100_000 {
            return Err(BotLogicError::DataApi {
                classification: "invalid_response".to_string(),
                status_code: None,
                retry_after_secs: None,
                message: "API personal address list pagination is invalid.".to_string(),
            });
        }
        offset = next;
    }
    Ok(rows)
}

fn resolve_schedule_hash(day_message: &DayMessageState) -> &str {
    if !day_message.notification_hash.trim().is_empty() {
        &day_message.notification_hash
    } else {
        &day_message.content_hash
    }
}

fn is_schedule_hash_equivalent(
    previous_schedule_hash: &str,
    current_schedule_hash: &str,
    legacy_current_schedule_hash: &str,
) -> bool {
    if previous_schedule_hash.trim().is_empty() {
        return false;
    }
    previous_schedule_hash == current_schedule_hash
        || previous_schedule_hash == legacy_current_schedule_hash
}

fn expected_publication_days(
    local: &ChannelSubscriptionState,
    config: &BotRuntimeConfig,
    legacy_region: Option<&LegacyRegionObservation>,
    zone: Tz,
    now_utc: DateTime<Utc>,
) -> Vec<i64> {
    let is_current_day = |epoch: i64| resolve_publish_day_label(epoch, zone, now_utc).is_some();
    let mut expected: BTreeSet<i64> = local
        .day_messages
        .values()
        .map(|d| d.day_epoch)
        .filter(|&e| is_current_day(e))
        .collect();

    if let Some(legacy) = legacy_region {
        let source_matches = config
            .bot
            .region_sources
            .get(&local.region_id)
            .is_some_and(|url| url == &legacy.source_url);
        if source_matches {
            let age = now_utc - legacy.observed_at_utc;
            let max_mins = (f64::from(config.bot.sync_interval_minutes) * 2.0).clamp(1.0, 15.0);
            let max_age = Duration::milliseconds((max_mins * 60_000.0) as i64);
            if age >= Duration::zero() && age <= max_age {
                for epoch in resolve_target_day_epochs(&legacy.schedule, zone, now_utc) {
                    if is_current_day(epoch) {
                        expected.insert(epoch);
                    }
                }
            }
        }
    }

    expected.into_iter().collect()
}

struct UnpublishedDayCheck<'a> {
    local: &'a ChannelSubscriptionState,
    schedule: &'a Value,
    group: Option<&'a str>,
    caption: &'a DayCaptionBuildResult,
    epoch: i64,
    existing: Option<&'a DayMessageState>,
    zone: Tz,
    config: &'a BotRuntimeConfig,
    legacy_region: Option<&'a LegacyRegionObservation>,
    now_utc: DateTime<Utc>,
}

fn is_intentionally_unpublished_day_ready(ctx: &UnpublishedDayCheck<'_>) -> bool {
    let UnpublishedDayCheck {
        local,
        schedule,
        group,
        caption,
        epoch,
        existing,
        zone,
        config,
        legacy_region,
        now_utc,
    } = *ctx;
    if !config.bot.skip_publish_when_no_outages
        || local.is_all_groups_subscription
        || !caption.confirms_no_outages()
    {
        return false;
    }
    let Some(group) = group.filter(|g| !g.trim().is_empty()) else {
        return false;
    };
    let Some(legacy) = legacy_region else {
        return false;
    };
    let source_matches = config
        .bot
        .region_sources
        .get(&local.region_id)
        .is_some_and(|url| url == &legacy.source_url);
    if !source_matches {
        return false;
    }

    let age = now_utc - legacy.observed_at_utc;
    let max_mins = (f64::from(config.bot.sync_interval_minutes) * 2.0).clamp(1.0, 15.0);
    let max_age = Duration::milliseconds((max_mins * 60_000.0) as i64);
    if age < Duration::zero()
        || age > max_age
        || !resolve_target_day_epochs(&legacy.schedule, zone, now_utc).contains(&epoch)
    {
        return false;
    }

    let observed = ScheduleCaptionBuilder::build(
        &legacy.schedule,
        group,
        epoch,
        None,
        &local.address_label,
        local.group_label.as_deref(),
        None,
        zone,
        local.post_appearance_settings.as_ref(),
    );
    if !observed.confirms_no_outages() || observed.schedule_signature != caption.schedule_signature
    {
        return false;
    }

    let region_has_outages = ScheduleCaptionBuilder::any_group_has_outages_for_day(schedule, epoch);
    if region_has_outages
        != ScheduleCaptionBuilder::any_group_has_outages_for_day(&legacy.schedule, epoch)
    {
        return false;
    }

    let is_notice =
        existing.is_some_and(|ex| is_no_outages_notice_content_hash(Some(&ex.content_hash)));
    existing.is_none() || is_notice || !region_has_outages
}
