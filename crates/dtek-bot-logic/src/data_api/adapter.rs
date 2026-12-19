//! Central DTEK Data API schedule & address-state adapter.
//!
//! Ported from `DtekDataApiScheduleAdapter.cs`, `DtekDataApiScheduleAdapter.AddressSchedule.cs`,
//! `TelegramChannelOutageBotHostedService.cs` (`ResolveTargetDayEpochs`, `ReadSetupAddressLines`).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, NaiveDate, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{Map, Value};

use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    DataApiSnapshotObservation, DtekAddressLookupDisposition, DtekAddressLookupRequest,
    DtekAddressLookupResult, DtekDataApiRegionSchedule, DtekDataApiSubscription,
    DtekRegionSnapshot, HourState,
};
use dtek_core::regions::source_id_for_region;
use dtek_core::time::KYIV_TZ;

use crate::outage_text::build_manual_group_label;
use crate::parsing::{is_strict_gpv_key, try_normalize_manual_group_key};

/// Resolved power-line option for a house address during setup or shared-address binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupAddressLine {
    pub id: String,
    pub label: String,
    pub group_key: String,
    pub group_label: String,
}

/// Extracts selectable power lines from a Data API personal address subscription.
#[must_use]
pub fn read_setup_address_lines(row: Option<&DtekDataApiSubscription>) -> Vec<SetupAddressLine> {
    let Some(row) = row else {
        return Vec::new();
    };

    if let Some(lines_array) = row
        .state
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|s| s.get("lines"))
        .and_then(Value::as_array)
    {
        let mut lines = Vec::new();
        let mut idx = 1usize;
        for line in lines_array {
            let Some(obj) = line.as_object() else {
                continue;
            };
            let Some(group) = obj
                .get("group")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|g| !g.is_empty())
            else {
                continue;
            };
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| idx.to_string());
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Лінія {idx}"));
            let group_label = obj
                .get("group_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| build_manual_group_label(group));
            lines.push(SetupAddressLine {
                id,
                label,
                group_key: group.to_string(),
                group_label,
            });
            idx += 1;
        }
        if !lines.is_empty() {
            return lines;
        }
    }

    if let Some(fallback) = &row.schedule_fallback {
        let mut fallback_lines = Vec::new();
        let mut idx = 1usize;
        for group in &fallback.groups {
            let trimmed = group.trim();
            if !trimmed.is_empty() {
                fallback_lines.push(SetupAddressLine {
                    id: idx.to_string(),
                    label: format!("Лінія {idx}"),
                    group_key: trimmed.to_string(),
                    group_label: build_manual_group_label(trimmed),
                });
                idx += 1;
            }
        }
        if !fallback_lines.is_empty() {
            return fallback_lines;
        }
    }

    Vec::new()
}

/// Resolves publishable day epochs (local today, plus local tomorrow if `>= 23:00` or any group
/// has scheduled outages), matching `TelegramChannelOutageBotHostedService.ResolveTargetDayEpochs`.
#[must_use]
pub fn resolve_target_day_epochs(
    schedule_root: &Value,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Vec<i64> {
    let Some(data) = schedule_root
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };

    let now_local = now_utc.with_timezone(&tz);
    let today = now_local.date_naive();
    let tomorrow = today.succ_opt();

    let mut epochs: BTreeSet<i64> = BTreeSet::new();
    for key in data.keys() {
        if let Ok(epoch) = key.parse::<i64>() {
            if epoch > 0 {
                epochs.insert(epoch);
            }
        }
    }

    let mut result = Vec::new();
    for epoch in epochs {
        let Some(dt) = DateTime::<Utc>::from_timestamp(epoch, 0) else {
            continue;
        };
        let day = dt.with_timezone(&tz).date_naive();
        if day == today {
            result.push(epoch);
            continue;
        }
        if Some(day) != tomorrow {
            continue;
        }
        if now_local.hour() < 23
            && !ScheduleCaptionBuilder::any_group_has_outages_for_day(schedule_root, epoch)
        {
            continue;
        }
        result.push(epoch);
    }
    result
}

/// Strict conversion of a Data API personal address subscription to a legacy address lookup result
/// (`DtekDataApiScheduleAdapter.ToLegacyLookup`).
#[must_use]
pub fn to_legacy_lookup(
    subscription: &DtekDataApiSubscription,
    preferred_group_key: Option<&str>,
    preferred_line_id: Option<&str>,
    previous_line_count: i32,
    line_selection_needs_confirmation: bool,
    now_utc: DateTime<Utc>,
) -> DtekAddressLookupResult {
    if !subscription.enabled || !subscription.monitoring_active {
        return failed_lookup("Відстеження адреси призупинено.");
    }
    let Some(state) = subscription.state.as_ref().and_then(Value::as_object) else {
        return waiting_lookup(subscription, "Очікуємо підтверджені дані цього будинку.");
    };
    let Some(address) = state.get("address").and_then(Value::as_object) else {
        return failed_lookup("Отримано стан іншої адреси.");
    };
    if (
        json_text_obj(address, "source_id").as_deref(),
        json_text_obj(address, "settlement").as_deref(),
        json_text_obj(address, "street").as_deref(),
        json_text_obj(address, "building").as_deref(),
    ) != (
        Some(subscription.source_id.as_str()),
        Some(subscription.settlement.as_str()),
        Some(subscription.street.as_str()),
        Some(subscription.building.as_str()),
    ) {
        return failed_lookup("Отримано стан іншої адреси.");
    }

    let Some(address_available) = state.get("address_available").and_then(Value::as_bool) else {
        return failed_lookup("Отримано неповний стан будинку.");
    };
    let Some(schedule_applicable) = state.get("schedule_applicable").and_then(Value::as_bool)
    else {
        return failed_lookup("Отримано неповний стан будинку.");
    };
    let Some(outage) = state.get("outage").and_then(Value::as_object) else {
        return failed_lookup("Отримано неповний стан будинку.");
    };

    if !address_available {
        return waiting_lookup(
            subscription,
            "Постачальник тимчасово не підтверджує дані цього будинку.",
        );
    }

    if !schedule_applicable {
        let emergency = state
            .get("schedule_status")
            .and_then(Value::as_object)
            .and_then(|s| json_text_obj(s, "reason"))
            .as_deref()
            == Some("emergency_without_hourly_schedule");
        return DtekAddressLookupResult {
            success: false,
            disposition: if emergency {
                DtekAddressLookupDisposition::EmergencyWithoutSchedule
            } else {
                DtekAddressLookupDisposition::Waiting
            },
            error: Some(
                "Постачальник не підтверджує застосовність погодинного графіка до цього будинку."
                    .to_string(),
            ),
            ..DtekAddressLookupResult::default()
        };
    }

    let retained = subscription.is_stale;
    if retained {
        let status_retained = subscription
            .data_status
            .as_ref()
            .is_some_and(|s| s.status == "retained");
        let compat_verified = subscription
            .telegram_compat
            .as_ref()
            .is_some_and(|c| c.version == 1 && c.verified);
        let checked_valid = subscription
            .last_checked_at
            .as_deref()
            .is_some_and(|ts| DateTime::parse_from_rfc3339(ts).is_ok());
        if !status_retained || !compat_verified || !checked_valid {
            return waiting_lookup(
                subscription,
                "Очікуємо підтвердження збережених даних будинку.",
            );
        }
    }

    let Some(all_lines) = state.get("lines").and_then(Value::as_array) else {
        return failed_lookup("Постачальник ще не підтвердив лінії живлення.");
    };

    let trimmed_pref_line = preferred_line_id.map(str::trim).filter(|s| !s.is_empty());
    let candidates: Vec<&Value> = match trimmed_pref_line {
        None => all_lines.iter().collect(),
        Some(pref_id) => all_lines
            .iter()
            .filter(|line| json_text(line, "id").as_deref() == Some(pref_id))
            .collect(),
    };
    if trimmed_pref_line.is_some() && candidates.len() != 1 {
        return waiting_lookup(
            subscription,
            "Постачальник поки не підтверджує вибрану лінію будинку.",
        );
    }

    if let Some(schedule_status) = state.get("schedule_status") {
        let availability = json_text(schedule_status, "availability");
        if !schedule_status.is_object()
            || !matches!(
                availability.as_deref(),
                Some("available" | "context_only" | "unavailable" | "unknown")
            )
        {
            return failed_lookup("Отримано некоректний стан погодинного графіка.");
        }
        let reason = json_text(schedule_status, "reason");
        let selected_schedule_available = trimmed_pref_line.is_some()
            && matches!(availability.as_deref(), Some("unknown" | "unavailable"))
            && matches!(
                reason.as_deref(),
                Some("group_not_reported" | "schedule_not_published")
            )
            && candidates
                .first()
                .is_some_and(|line| has_current_selected_line_schedule(line, now_utc));
        if availability.as_deref() != Some("available") && !selected_schedule_available {
            return waiting_lookup(subscription, "Погодинний графік будинку поки недоступний.");
        }
    }

    let mut groups: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut line_groups: Vec<(Option<String>, String)> = Vec::new();
    for line in &candidates {
        let Some(line_obj) = line.as_object() else {
            return failed_lookup("Не визначено групу однієї з ліній живлення.");
        };
        if let Some(schedule) = line_obj.get("schedule") {
            if json_bool(schedule, "context_only", false) {
                return waiting_lookup(
                    subscription,
                    "Графік лінії зараз має лише довідковий характер.",
                );
            }
        }
        let Some(group_val) = line_obj.get("group") else {
            return failed_lookup("Не визначено групу однієї з ліній живлення.");
        };
        if !group_val.is_string() && !group_val.is_null() {
            return failed_lookup("Не визначено групу однієї з ліній живлення.");
        }
        let Some(group) = group_val
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
        else {
            return waiting_lookup(
                subscription,
                "Постачальник ще не підтвердив групу однієї з ліній живлення.",
            );
        };
        groups
            .entry(group.clone())
            .or_insert_with(|| json_text_obj(line_obj, "group_name"));
        line_groups.push((json_text_obj(line_obj, "id"), group));
    }

    let normalized_preferred = preferred_group_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            if raw.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("GPV")) {
                raw.to_ascii_uppercase()
            } else {
                format!("GPV{raw}")
            }
        });
    let preferred_match = normalized_preferred.as_deref().and_then(|norm| {
        let raw_trimmed = preferred_group_key.map(str::trim).unwrap_or("");
        groups
            .keys()
            .find(|k| k.eq_ignore_ascii_case(norm) || k.eq_ignore_ascii_case(raw_trimmed))
            .cloned()
    });

    let selected_lines: &[(Option<String>, String)] = if trimmed_pref_line.is_some() {
        &line_groups
    } else {
        &[]
    };
    if let [only_selected] = selected_lines {
        if line_selection_needs_confirmation
            || (previous_line_count > 0 && previous_line_count != all_lines.len() as i32)
        {
            if let Some(norm) = normalized_preferred.as_deref() {
                if only_selected.1 != norm {
                    return DtekAddressLookupResult {
                        success: false,
                        disposition: DtekAddressLookupDisposition::Waiting,
                        requires_line_selection: true,
                        error: Some(
                            "Перелік ліній будинку змінився; перевірте вибір лінії в налаштуваннях адреси."
                                .to_string(),
                        ),
                        ..DtekAddressLookupResult::default()
                    };
                }
            }
        }
    }

    if groups.len() > 1 && preferred_match.is_none() && selected_lines.is_empty() {
        return failed_lookup(
            "Будинок має кілька груп живлення; окреме відображення ліній ще не підключене.",
        );
    }
    if groups.is_empty() {
        return waiting_lookup(
            subscription,
            "Постачальник ще не підтвердив групу живлення цього будинку.",
        );
    }

    let selected_group = if groups.len() == 1 {
        match groups.keys().next() {
            Some(g) => g.clone(),
            None => {
                return waiting_lookup(
                    subscription,
                    "Постачальник ще не підтвердив групу живлення цього будинку.",
                );
            }
        }
    } else if let [only_selected] = selected_lines {
        only_selected.1.clone()
    } else if let Some(pref) = preferred_match {
        pref
    } else {
        return failed_lookup(
            "Будинок має кілька груп живлення; окреме відображення ліній ще не підключене.",
        );
    };

    let matching_lines: Vec<&(Option<String>, String)> = line_groups
        .iter()
        .filter(|(_, g)| g == &selected_group)
        .collect();
    let line_id = if let [only_selected] = selected_lines {
        only_selected.0.clone()
    } else if let [only_match] = matching_lines.as_slice() {
        only_match.0.clone()
    } else {
        None
    };

    let mut sub_type = trimmed_json_text_obj(outage, "sub_type");
    if sub_type.is_none()
        && subscription.id > 0
        && !subscription
            .telegram_compat
            .as_ref()
            .is_some_and(|c| c.version == 1 && c.verified)
    {
        return waiting_lookup(
            subscription,
            DtekAddressLookupResult::PENDING_ADDRESS_DETAILS,
        );
    }
    if sub_type.is_none() {
        if let Some(compat) = &subscription.telegram_compat {
            if compat.version == 1 && compat.verified {
                sub_type = compat
                    .outage_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
        }
    }
    let start = trimmed_json_text_obj(outage, "start_text");
    let end = crate::outage_text::current_estimate(subscription, now_utc);
    let updated = trimmed_json_text_obj(outage, "source_update")
        .or_else(|| trimmed_json_text_obj(state, "source_update"));
    let outage_info = format_outage_info(
        sub_type.as_deref(),
        start.as_deref(),
        end.as_deref(),
        updated.as_deref(),
    );

    DtekAddressLookupResult {
        success: true,
        group_key: Some(selected_group.clone()),
        line_id,
        line_count: all_lines.len() as i32,
        requires_line_selection: false,
        group_not_reported: false,
        disposition: if retained {
            DtekAddressLookupDisposition::Retained
        } else {
            DtekAddressLookupDisposition::Normal
        },
        group_label: Some(legacy_group_label(&selected_group)),
        outage_sub_type: sub_type,
        outage_start_date: start,
        outage_end_date: end,
        outage_update_timestamp: updated,
        outage_info,
        error: None,
        data_status: None,
    }
}

/// Publication-facing lookup that allows contextual reference schedules (`ReferenceOnly`)
/// when primary house facts are waiting or unavailable (`DtekDataApiScheduleAdapter.ToLegacyPublicationLookup`).
#[must_use]
pub fn to_legacy_publication_lookup(
    subscription: &DtekDataApiSubscription,
    preferred_group_key: Option<&str>,
    preferred_line_id: Option<&str>,
    allow_saved_group_fallback: bool,
    previous_line_count: i32,
    line_selection_needs_confirmation: bool,
    now_utc: DateTime<Utc>,
) -> DtekAddressLookupResult {
    let confirmed = to_legacy_lookup(
        subscription,
        preferred_group_key,
        preferred_line_id,
        previous_line_count,
        line_selection_needs_confirmation,
        now_utc,
    );
    if allow_saved_group_fallback
        && confirmed.success
        && confirmed.disposition == DtekAddressLookupDisposition::Retained
    {
        if let Some(group_key) = confirmed.group_key.as_deref() {
            return reference_lookup(group_key, confirmed.line_id.as_deref(), false);
        }
    }
    let schedule_inapplicable = subscription
        .state
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|s| s.get("schedule_applicable"))
        .and_then(Value::as_bool)
        == Some(false);
    if confirmed.success
        || !confirmed.is_deferred()
        || confirmed.disposition == DtekAddressLookupDisposition::EmergencyWithoutSchedule
        || schedule_inapplicable
    {
        return confirmed;
    }

    if allow_saved_group_fallback {
        if let Some(pref) = preferred_group_key.filter(|g| !g.trim().is_empty()) {
            if is_strict_gpv_key(pref) {
                return reference_lookup(
                    pref,
                    preferred_line_id,
                    confirmed.requires_line_selection,
                );
            }
        }
    }

    let Some(reference) = &subscription.schedule_fallback else {
        return confirmed;
    };
    if reference.status != "available"
        || !reference.display_schedule
        || reference.group_confirmed
        || reference.groups.len() != 1
        || reference.lines.len() != 1
    {
        return confirmed;
    }
    let (Some(group), Some(line)) = (reference.groups.first(), reference.lines.first()) else {
        return confirmed;
    };
    if !is_strict_gpv_key(group)
        || line.group != *group
        || !json_bool(&line.schedule, "context_only", false)
        || preferred_group_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|pref| !pref.eq_ignore_ascii_case(group))
    {
        return confirmed;
    }

    reference_lookup(group, preferred_line_id, confirmed.requires_line_selection)
}

/// Fills a missing selected-group day (`today` or `tomorrow` in `Europe/Kyiv`) from a confirmed
/// house line's per-address schedule (`DtekDataApiScheduleAdapter.WithAddressSchedule`).
#[must_use]
pub fn with_address_schedule(
    region: &DtekDataApiRegionSchedule,
    personal: &DtekDataApiSubscription,
    lookup: &DtekAddressLookupResult,
    now_utc: DateTime<Utc>,
) -> DtekDataApiRegionSchedule {
    with_address_schedule_cow(region, personal, lookup, now_utc).into_owned()
}

/// Zero-copy variant of [`with_address_schedule`] returning `Cow::Borrowed(region)` when no
/// per-address day patch is needed (the common case).
#[must_use]
pub fn with_address_schedule_cow<'a>(
    region: &'a DtekDataApiRegionSchedule,
    personal: &DtekDataApiSubscription,
    lookup: &DtekAddressLookupResult,
    now_utc: DateTime<Utc>,
) -> Cow<'a, DtekDataApiRegionSchedule> {
    if region.is_stale
        || personal.is_stale
        || !personal.enabled
        || !personal.monitoring_active
        || personal.data_status.as_ref().map(|s| s.status.as_str()) != Some("current")
        || region.source_id != personal.source_id
        || !lookup.success
        || lookup.disposition != DtekAddressLookupDisposition::Normal
    {
        return Cow::Borrowed(region);
    }
    let Some(group_key) = lookup.group_key.as_deref().filter(|s| !s.trim().is_empty()) else {
        return Cow::Borrowed(region);
    };
    let Some(state) = personal.state.as_ref().and_then(Value::as_object) else {
        return Cow::Borrowed(region);
    };
    let Some(address) = state.get("address").and_then(Value::as_object) else {
        return Cow::Borrowed(region);
    };
    if (
        json_text_obj(address, "source_id").as_deref(),
        json_text_obj(address, "settlement").as_deref(),
        json_text_obj(address, "street").as_deref(),
        json_text_obj(address, "building").as_deref(),
    ) != (
        Some(personal.source_id.as_str()),
        Some(personal.settlement.as_str()),
        Some(personal.street.as_str()),
        Some(personal.building.as_str()),
    ) {
        return Cow::Borrowed(region);
    }
    let Some(lines) = state.get("lines").and_then(Value::as_array) else {
        return Cow::Borrowed(region);
    };
    let Some(region_fact_obj) = region.fact.as_object() else {
        return Cow::Borrowed(region);
    };
    if !region.preset.is_object() {
        return Cow::Borrowed(region);
    }

    let lookup_line_id = lookup
        .line_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let selected: Vec<&Value> = lines
        .iter()
        .filter(|line| {
            json_text(line, "group").as_deref() == Some(group_key)
                && lookup_line_id.is_none_or(|lid| json_text(line, "id").as_deref() == Some(lid))
        })
        .collect();
    let [selected_line] = selected.as_slice() else {
        return Cow::Borrowed(region);
    };
    let Some(schedule) = selected_line.get("schedule").and_then(Value::as_object) else {
        return Cow::Borrowed(region);
    };
    if schedule
        .get("context_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Cow::Borrowed(region);
    }
    let Some(days) = schedule.get("days").and_then(Value::as_object) else {
        return Cow::Borrowed(region);
    };

    let today: NaiveDate = now_utc.with_timezone(&KYIV_TZ).date_naive();
    let tomorrow = today.succ_opt();
    let existing_data = region_fact_obj.get("data").and_then(Value::as_object);

    // Collect only the days that actually need patching before cloning `fact`/`preset`.
    let mut patches: Vec<(&str, &Map<String, Value>)> = Vec::new();
    for (day_name, day_val) in days {
        let Ok(epoch) = day_name.parse::<i64>() else {
            continue;
        };
        if epoch <= 0 {
            continue;
        }
        let Some(dt) = DateTime::<Utc>::from_timestamp(epoch, 0) else {
            continue;
        };
        let local = dt.with_timezone(&KYIV_TZ);
        if local.time() != chrono::NaiveTime::MIN {
            continue;
        }
        let date = local.date_naive();
        if date != today && Some(date) != tomorrow {
            continue;
        }
        let expected_date = date.format("%Y-%m-%d").to_string();
        if json_text(day_val, "date").as_deref() != Some(expected_date.as_str()) {
            continue;
        }
        let Some(hours) = day_val.get("hours").and_then(Value::as_object) else {
            continue;
        };
        if !is_valid_24h_address_hours(hours) {
            continue;
        }

        let already_present = existing_data
            .and_then(|data| data.get(day_name))
            .and_then(Value::as_object)
            .and_then(|groups| groups.get(group_key))
            .and_then(Value::as_object)
            .is_some_and(|existing| !existing.is_empty());
        if already_present {
            continue;
        }

        patches.push((day_name.as_str(), hours));
    }

    if patches.is_empty() {
        return Cow::Borrowed(region);
    }

    let mut fact_obj = region_fact_obj.clone();
    let mut data_obj = existing_data.cloned().unwrap_or_default();
    for (day_name, hours) in patches {
        let mut day_groups = data_obj
            .get(day_name)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        day_groups.insert(group_key.to_string(), Value::Object(hours.clone()));
        data_obj.insert(day_name.to_string(), Value::Object(day_groups));
    }

    fact_obj.insert("data".to_string(), Value::Object(data_obj));
    let mut preset_obj = region.preset.as_object().cloned().unwrap_or_default();
    for field in ["time_type", "time_zone"] {
        if !preset_obj.get(field).is_some_and(Value::is_object) {
            if let Some(val) = schedule.get(field).filter(|v| v.is_object()) {
                preset_obj.insert(field.to_string(), val.clone());
            }
        }
    }

    Cow::Owned(DtekDataApiRegionSchedule {
        source_id: region.source_id.clone(),
        region: region.region.clone(),
        affiliation: region.affiliation.clone(),
        source_url: region.source_url.clone(),
        snapshot_id: 0,
        observed_at: String::new(),
        last_checked_at: region.last_checked_at.clone(),
        schedule_source: region.schedule_source.clone(),
        is_stale: region.is_stale,
        fact: Value::Object(fact_obj),
        preset: Value::Object(preset_obj),
        messages: region.messages.clone(),
    })
}

/// Optional per-subscription lookup hints passed to [`to_legacy_region_snapshot`].
#[derive(Debug, Default)]
pub struct RegionSnapshotHints<'a> {
    pub region_affiliation: Option<&'a str>,
    pub preferred_groups: Option<&'a HashMap<String, Option<String>>>,
    pub include_reference_schedules: bool,
    pub preferred_line_ids: Option<&'a HashMap<String, Option<String>>>,
    pub previous_line_counts: Option<&'a HashMap<String, i32>>,
    pub line_selections_needing_confirmation: Option<&'a HashMap<String, bool>>,
}

/// Adapts a Data API region schedule and per-address subscription states into a legacy
/// `DtekRegionSnapshot` (`DtekDataApiScheduleAdapter.ToLegacyRegionSnapshot`).
#[must_use]
pub fn to_legacy_region_snapshot(
    region_id: &str,
    region: &DtekDataApiRegionSchedule,
    requests: &[DtekAddressLookupRequest],
    subscriptions_by_legacy_key: &HashMap<String, DtekDataApiSubscription>,
    hints: &RegionSnapshotHints<'_>,
    now_utc: DateTime<Utc>,
) -> DtekRegionSnapshot {
    if source_id_for_region(region_id) != Some(region.source_id.as_str())
        || !region.fact.is_object()
        || !region.preset.is_object()
    {
        return DtekRegionSnapshot::failed(
            "Не вдалося прочитати графік регіону. Повторимо перевірку автоматично.",
        );
    }
    if region.is_stale {
        return DtekRegionSnapshot::failed(
            "Збережений графік регіону застарів; очікуємо оновлення.",
        );
    }

    let mut results = HashMap::new();
    for request in requests {
        let matched = subscriptions_by_legacy_key
            .get(&request.subscription_key)
            .filter(|sub| {
                (
                    sub.source_id.as_str(),
                    sub.settlement.as_str(),
                    sub.street.as_str(),
                    sub.building.as_str(),
                ) == (
                    region.source_id.as_str(),
                    request.city.as_str(),
                    request.street.as_str(),
                    request.house.as_str(),
                )
            });
        let Some(subscription) = matched else {
            results.insert(
                request.subscription_key.clone(),
                failed_lookup("Адресу ще не підключено до відстеження."),
            );
            continue;
        };

        let pref_group = hints
            .preferred_groups
            .and_then(|m| m.get(&request.subscription_key))
            .and_then(|opt| opt.as_deref());
        let pref_line = hints
            .preferred_line_ids
            .and_then(|m| m.get(&request.subscription_key))
            .and_then(|opt| opt.as_deref());
        let prev_lines = hints
            .previous_line_counts
            .and_then(|m| m.get(&request.subscription_key))
            .copied()
            .unwrap_or(0);
        let needs_confirm = hints
            .line_selections_needing_confirmation
            .and_then(|m| m.get(&request.subscription_key))
            .copied()
            .unwrap_or(false);

        let mut lookup = if hints.include_reference_schedules {
            to_legacy_publication_lookup(
                subscription,
                pref_group,
                pref_line,
                true,
                prev_lines,
                needs_confirm,
                now_utc,
            )
        } else {
            to_legacy_lookup(
                subscription,
                pref_group,
                pref_line,
                prev_lines,
                needs_confirm,
                now_utc,
            )
        };

        if lookup.success && lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly {
            let group_present_in_region = lookup.group_key.as_deref().is_some_and(|gk| {
                region
                    .fact
                    .get("data")
                    .and_then(Value::as_object)
                    .is_some_and(|days| {
                        days.values().any(|day| {
                            day.as_object()
                                .and_then(|d| d.get(gk))
                                .is_some_and(Value::is_object)
                        })
                    })
            });
            if !group_present_in_region {
                lookup = DtekAddressLookupResult {
                    success: false,
                    disposition: DtekAddressLookupDisposition::ReferenceOnly,
                    requires_line_selection: lookup.requires_line_selection,
                    error: Some("Очікуємо доступний довідковий графік збереженої черги.".into()),
                    ..DtekAddressLookupResult::default()
                };
            }
        }

        lookup.group_not_reported = explicitly_missing_group(subscription, pref_line);
        lookup.data_status = subscription.data_status.clone();
        results.insert(request.subscription_key.clone(), lookup);
    }

    #[derive(serde::Serialize)]
    struct LegacySchedulePayload<'a> {
        #[serde(rename = "regionId")]
        region_id: &'a str,
        #[serde(rename = "regionAffiliation")]
        region_affiliation: &'a str,
        #[serde(rename = "referenceOnly", skip_serializing_if = "Option::is_none")]
        reference_only: Option<bool>,
        fact: &'a Value,
        preset: &'a Value,
    }

    let effective = if let [only_request] = requests {
        let key = &only_request.subscription_key;
        if let (Some(addr), Some(sel)) = (subscriptions_by_legacy_key.get(key), results.get(key)) {
            with_address_schedule_cow(region, addr, sel, now_utc)
        } else {
            Cow::Borrowed(region)
        }
    } else {
        Cow::Borrowed(region)
    };

    // Scope this marker to the address-specific copy. Regional history must never
    // inherit an individual address's trust state, even for an unpatched schedule.
    let reference_only = matches!(requests, [request] if results.get(&request.subscription_key)
        .is_some_and(|lookup| lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly));
    let affiliation = hints.region_affiliation.unwrap_or(&region.affiliation);
    let schedule_json = serde_json::to_string(&LegacySchedulePayload {
        region_id,
        region_affiliation: affiliation,
        reference_only: reference_only.then_some(true),
        fact: &effective.fact,
        preset: &effective.preset,
    })
    .unwrap_or_default();
    let source_schedule_json = match &effective {
        Cow::Borrowed(_) if !reference_only => schedule_json.clone(),
        _ => serde_json::to_string(&LegacySchedulePayload {
            region_id,
            region_affiliation: affiliation,
            reference_only: None,
            fact: &region.fact,
            preset: &region.preset,
        })
        .unwrap_or_default(),
    };

    DtekRegionSnapshot::ok(
        schedule_json,
        results,
        Some(source_schedule_json),
        source_observation(region),
    )
}

fn source_observation(region: &DtekDataApiRegionSchedule) -> Option<DataApiSnapshotObservation> {
    if region.snapshot_id <= 0 {
        return None;
    }
    let observed_at_utc = DateTime::parse_from_rfc3339(&region.observed_at)
        .ok()
        .map(|dt| dt.with_timezone(&Utc));
    Some(DataApiSnapshotObservation {
        snapshot_id: region.snapshot_id,
        observed_at_utc,
    })
}

// A stale response can still contain an old group_not_reported marker. It
// must never shorten the grace period for a failed address check.
pub(super) fn explicitly_missing_group(
    row: &DtekDataApiSubscription,
    line_id: Option<&str>,
) -> bool {
    if row.is_stale
        || row
            .data_status
            .as_ref()
            .is_some_and(|s| s.status != "current")
        || row
            .availability
            .as_deref()
            .is_some_and(|s| s != "available")
    {
        return false;
    }
    let Some(state) = row.state.as_ref() else {
        return false;
    };
    if state["address_available"] != true || state["schedule_applicable"] != true {
        return false;
    }
    let missing = |line: &Value| {
        line.get("group")
            .is_some_and(|g| g.is_null() || g.as_str().is_some_and(|s| s.trim().is_empty()))
    };
    let lines = state["lines"].as_array().map_or(&[][..], Vec::as_slice);
    if let Some(id) = line_id.map(str::trim).filter(|s| !s.is_empty()) {
        // A sibling with no group says nothing about the selected line.
        if let Some(line) = lines.iter().find(|l| l["id"] == id) {
            return missing(line);
        }
        if !lines.is_empty() {
            return false;
        }
    }
    state["schedule_status"]["reason"] == "group_not_reported"
        || (!lines.is_empty() && lines.iter().all(missing))
}

fn has_current_selected_line_schedule(line: &Value, now_utc: DateTime<Utc>) -> bool {
    let Some(schedule) = line.get("schedule").and_then(Value::as_object) else {
        return false;
    };
    if schedule
        .get("context_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    let Some(days) = schedule.get("days").and_then(Value::as_object) else {
        return false;
    };
    let today = now_utc.with_timezone(&KYIV_TZ).date_naive();
    let epoch = dtek_core::time::local_day_epoch(today, KYIV_TZ).to_string();
    days.get(&epoch).is_some_and(|day| {
        json_text(day, "date").as_deref() == Some(today.format("%Y-%m-%d").to_string().as_str())
            && day
                .get("hours")
                .and_then(Value::as_object)
                .is_some_and(is_valid_24h_address_hours)
    })
}

fn is_valid_24h_address_hours(hours: &Map<String, Value>) -> bool {
    if hours.len() != 24 {
        return false;
    }
    for (k, v) in hours {
        let Ok(hour) = k.parse::<u32>() else {
            return false;
        };
        if !(1..=24).contains(&hour) || hour.to_string() != *k {
            return false;
        }
        let Some(state) = v.as_str() else {
            return false;
        };
        if HourState::from_token(state) == HourState::Unknown {
            return false;
        }
    }
    true
}

fn failed_lookup(message: &str) -> DtekAddressLookupResult {
    DtekAddressLookupResult {
        success: false,
        error: Some(message.to_string()),
        ..DtekAddressLookupResult::default()
    }
}

fn waiting_lookup(
    subscription: &DtekDataApiSubscription,
    message: &str,
) -> DtekAddressLookupResult {
    DtekAddressLookupResult {
        success: false,
        error: Some(message.to_string()),
        disposition: if subscription.schedule_fallback.is_none() {
            DtekAddressLookupDisposition::Waiting
        } else {
            DtekAddressLookupDisposition::ReferenceOnly
        },
        ..DtekAddressLookupResult::default()
    }
}

fn reference_lookup(
    group: &str,
    line_id: Option<&str>,
    requires_line_selection: bool,
) -> DtekAddressLookupResult {
    DtekAddressLookupResult {
        success: true,
        disposition: DtekAddressLookupDisposition::ReferenceOnly,
        line_id: line_id.map(str::to_string),
        requires_line_selection,
        group_key: Some(group.to_string()),
        group_label: Some(format!(
            "{}{}",
            legacy_group_label(group),
            ScheduleCaptionBuilder::REFERENCE_GROUP_SUFFIX
        )),
        ..DtekAddressLookupResult::default()
    }
}

fn legacy_group_label(group: &str) -> String {
    match try_normalize_manual_group_key(group) {
        Some(norm) => build_manual_group_label(&norm),
        None => group.to_string(),
    }
}

fn json_bool(val: &Value, field: &str, fallback: bool) -> bool {
    val.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_bool)
        .unwrap_or(fallback)
}

fn json_text(val: &Value, field: &str) -> Option<String> {
    json_text_obj(val.as_object()?, field)
}

fn json_text_obj(obj: &Map<String, Value>, field: &str) -> Option<String> {
    match obj.get(field)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn trimmed_json_text_obj(obj: &Map<String, Value>, field: &str) -> Option<String> {
    json_text_obj(obj, field)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn format_outage_info(
    sub_type: Option<&str>,
    start: Option<&str>,
    end: Option<&str>,
    updated: Option<&str>,
) -> Option<String> {
    let sub_type = sub_type.map(str::trim).filter(|s| !s.is_empty());
    let start = start.map(str::trim).filter(|s| !s.is_empty());
    let end = end.map(str::trim).filter(|s| !s.is_empty());
    let updated = updated.map(str::trim).filter(|s| !s.is_empty());

    if sub_type.is_none() && start.is_none() && end.is_none() {
        return None;
    }

    let mut parts = Vec::new();
    if let Some(st) = sub_type {
        parts.push(st.to_string());
    }
    if start.is_some() || end.is_some() {
        let range = format!("{} - {}", start.unwrap_or(""), end.unwrap_or(""));
        let cleaned = range.trim().trim_matches('-').trim();
        if !cleaned.is_empty() {
            parts.push(cleaned.to_string());
        }
    }
    if let Some(upd) = updated {
        parts.push(format!("Оновлено: {upd}"));
    }
    Some(parts.join("; "))
}
