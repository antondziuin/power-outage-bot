use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, Duration, Utc};
use dtek_core::models::bot_state::{
    DtekAddressLookupDisposition, DtekAddressLookupRequest, DtekAddressLookupResult,
    DtekRegionSnapshot,
};
use dtek_core::models::data_api::{DtekDataApiRegionSchedule, DtekDataApiSubscription};
use dtek_core::models::metrics::DataApiSnapshotObservation;
use dtek_core::regions::source_id_for_region;
use dtek_core::time::{utc_to_local_date, KYIV_TZ};
use regex::Regex;
use serde_json::{json, Map, Value};

static STRICT_GPV_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\AGPV[1-9][0-9]*\.[1-9][0-9]*\z").ok());

static GPV_LABEL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)GPV\s*(?P<major>\d+)\.(?P<minor>\d+)").ok());

/// Optional context for [`DtekDataApiScheduleAdapter::to_legacy_region_snapshot`].
#[derive(Debug, Default)]
pub struct RegionSnapshotAdapterOptions<'a> {
    pub region_affiliation: Option<&'a str>,
    pub preferred_groups_by_legacy_key: Option<&'a HashMap<String, Option<String>>>,
    pub include_reference_schedules: bool,
    pub preferred_line_ids_by_legacy_key: Option<&'a HashMap<String, Option<String>>>,
    pub previous_line_counts_by_legacy_key: Option<&'a HashMap<String, i32>>,
    pub line_selections_needing_confirmation: Option<&'a HashMap<String, bool>>,
    pub now_utc: Option<DateTime<Utc>>,
}

/// Optional per-subscription lookup context for [`DtekDataApiScheduleAdapter`].
#[derive(Debug, Default, Clone, Copy)]
pub struct LookupAdapterOptions<'a> {
    pub preferred_group_key: Option<&'a str>,
    pub preferred_line_id: Option<&'a str>,
    pub allow_saved_group_fallback: bool,
    pub previous_line_count: i32,
    pub line_selection_needs_confirmation: bool,
    pub now_utc: Option<DateTime<Utc>>,
}

/// Adapts cached central Data API facts into legacy renderer snapshots and address lookups.
///
/// Faithfully ports `DtekDataApiScheduleAdapter.cs` and `.AddressSchedule.cs`.
pub struct DtekDataApiScheduleAdapter;

impl DtekDataApiScheduleAdapter {
    pub fn to_legacy_region_snapshot(
        region_id: &str,
        region: &DtekDataApiRegionSchedule,
        requests: &[DtekAddressLookupRequest],
        subscriptions_by_legacy_key: &HashMap<String, DtekDataApiSubscription>,
        options: &RegionSnapshotAdapterOptions<'_>,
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

        let mut results: HashMap<String, DtekAddressLookupResult> =
            HashMap::with_capacity(requests.len());

        for request in requests {
            let Some(subscription) =
                find_case_insensitive(subscriptions_by_legacy_key, &request.subscription_key)
            else {
                results.insert(
                    request.subscription_key.clone(),
                    failed_lookup("Адресу ще не підключено до відстеження."),
                );
                continue;
            };
            if (
                subscription.source_id.as_str(),
                subscription.settlement.as_str(),
                subscription.street.as_str(),
                subscription.building.as_str(),
            ) != (
                region.source_id.as_str(),
                request.city.as_str(),
                request.street.as_str(),
                request.house.as_str(),
            ) {
                results.insert(
                    request.subscription_key.clone(),
                    failed_lookup("Адресу ще не підключено до відстеження."),
                );
                continue;
            }

            let preferred_group = options
                .preferred_groups_by_legacy_key
                .and_then(|m| find_case_insensitive(m, &request.subscription_key))
                .and_then(|opt| opt.as_deref());
            let preferred_line = options
                .preferred_line_ids_by_legacy_key
                .and_then(|m| find_case_insensitive(m, &request.subscription_key))
                .and_then(|opt| opt.as_deref());
            let previous_line_count = options
                .previous_line_counts_by_legacy_key
                .and_then(|m| find_case_insensitive(m, &request.subscription_key))
                .copied()
                .unwrap_or(0);
            let requires_selection = options
                .line_selections_needing_confirmation
                .and_then(|m| find_case_insensitive(m, &request.subscription_key))
                .copied()
                .unwrap_or(false);

            let lookup_opts = LookupAdapterOptions {
                preferred_group_key: preferred_group,
                preferred_line_id: preferred_line,
                allow_saved_group_fallback: true,
                previous_line_count,
                line_selection_needs_confirmation: requires_selection,
                now_utc: options.now_utc,
            };

            let mut lookup = if options.include_reference_schedules {
                Self::to_legacy_publication_lookup(subscription, lookup_opts)
            } else {
                Self::to_legacy_lookup(subscription, lookup_opts)
            };

            if lookup.success && lookup.disposition == DtekAddressLookupDisposition::ReferenceOnly {
                let group_key = lookup.group_key.as_deref().unwrap_or("");
                let has_regional_day = region
                    .fact
                    .get("data")
                    .and_then(Value::as_object)
                    .is_some_and(|days| {
                        days.values().any(|day| {
                            day.as_object()
                                .and_then(|d| d.get(group_key))
                                .is_some_and(Value::is_object)
                        })
                    });
                if !has_regional_day {
                    lookup = DtekAddressLookupResult {
                        disposition: DtekAddressLookupDisposition::ReferenceOnly,
                        requires_line_selection: lookup.requires_line_selection,
                        error: Some(
                            "Очікуємо доступний довідковий графік збереженої черги.".to_owned(),
                        ),
                        ..DtekAddressLookupResult::default()
                    };
                }
            }
            lookup.data_status = subscription.data_status.clone();
            results.insert(request.subscription_key.clone(), lookup);
        }

        // Single-address publication batches may merge that house's inline daily graph
        // into the rendered copy while keeping `source_schedule_json` strictly regional.
        let effective = if requests.len() == 1 {
            if let Some(req) = requests.first() {
                if let (Some(address), Some(selected)) = (
                    find_case_insensitive(subscriptions_by_legacy_key, &req.subscription_key),
                    results.get(&req.subscription_key),
                ) {
                    Self::with_address_schedule(region, address, selected, options.now_utc)
                } else {
                    region.clone()
                }
            } else {
                region.clone()
            }
        } else {
            region.clone()
        };

        let affiliation = options
            .region_affiliation
            .unwrap_or(region.affiliation.as_str());

        let schedule_json = json!({
            "regionId": region_id,
            "regionAffiliation": affiliation,
            "fact": effective.fact,
            "preset": effective.preset
        })
        .to_string();

        let source_schedule_json = json!({
            "regionId": region_id,
            "regionAffiliation": affiliation,
            "fact": region.fact,
            "preset": region.preset
        })
        .to_string();

        DtekRegionSnapshot::ok(
            schedule_json,
            results,
            Some(source_schedule_json),
            source_observation(region),
        )
    }

    pub fn to_legacy_publication_lookup(
        subscription: &DtekDataApiSubscription,
        options: LookupAdapterOptions<'_>,
    ) -> DtekAddressLookupResult {
        let confirmed = Self::to_legacy_lookup(subscription, options);
        if options.allow_saved_group_fallback
            && confirmed.success
            && confirmed.disposition == DtekAddressLookupDisposition::Retained
        {
            if let Some(group) = confirmed.group_key.as_deref() {
                return reference_lookup(group, confirmed.line_id.as_deref(), false);
            }
        }
        if confirmed.success
            || !confirmed.is_deferred()
            || confirmed.disposition == DtekAddressLookupDisposition::EmergencyWithoutSchedule
            || subscription
                .state
                .as_ref()
                .and_then(|s| s.get("schedule_applicable"))
                .and_then(Value::as_bool)
                == Some(false)
        {
            return confirmed;
        }

        if options.allow_saved_group_fallback {
            if let Some(pref) = options.preferred_group_key {
                if !pref.trim().is_empty() && is_strict_gpv(pref) {
                    return reference_lookup(
                        pref,
                        options.preferred_line_id,
                        confirmed.requires_line_selection,
                    );
                }
            }
        }

        let Some(reference) = subscription.schedule_fallback.as_ref() else {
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
        if !is_strict_gpv(group)
            || line.group != *group
            || !json_bool(&line.schedule, "context_only", false)
            || options
                .preferred_group_key
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .is_some_and(|p| !p.eq_ignore_ascii_case(group))
        {
            return confirmed;
        }

        reference_lookup(
            group,
            options.preferred_line_id,
            confirmed.requires_line_selection,
        )
    }

    pub fn to_legacy_lookup(
        subscription: &DtekDataApiSubscription,
        options: LookupAdapterOptions<'_>,
    ) -> DtekAddressLookupResult {
        if !subscription.enabled || !subscription.monitoring_active {
            return failed_lookup("Відстеження адреси призупинено.");
        }
        let Some(state) = subscription.state.as_ref().filter(|v| v.is_object()) else {
            return waiting_lookup(subscription, "Очікуємо підтверджені дані цього будинку.");
        };
        let Some(address) = state.get("address").filter(|v| v.is_object()) else {
            return failed_lookup("Отримано стан іншої адреси.");
        };
        if (
            json_text(address, "source_id").as_deref(),
            json_text(address, "settlement").as_deref(),
            json_text(address, "street").as_deref(),
            json_text(address, "building").as_deref(),
        ) != (
            Some(subscription.source_id.as_str()),
            Some(subscription.settlement.as_str()),
            Some(subscription.street.as_str()),
            Some(subscription.building.as_str()),
        ) {
            return failed_lookup("Отримано стан іншої адреси.");
        }

        let Some(address_available) = state.get("address_available").and_then(Value::as_bool)
        else {
            return failed_lookup("Отримано неповний стан будинку.");
        };
        let Some(schedule_applicable) = state.get("schedule_applicable").and_then(Value::as_bool)
        else {
            return failed_lookup("Отримано неповний стан будинку.");
        };
        let Some(outage) = state.get("outage").filter(|v| v.is_object()) else {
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
                .and_then(|s| json_text(s, "reason"))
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
                        .to_owned(),
                ),
                ..DtekAddressLookupResult::default()
            };
        }

        let retained = subscription.is_stale;
        if retained {
            let valid_retained = subscription
                .data_status
                .as_ref()
                .is_some_and(|d| d.status == "retained")
                && subscription
                    .telegram_compat
                    .as_ref()
                    .is_some_and(|c| c.version == 1 && c.verified)
                && subscription
                    .last_checked_at
                    .as_deref()
                    .is_some_and(|ts| DateTime::parse_from_rfc3339(ts).is_ok());
            if !valid_retained {
                return waiting_lookup(
                    subscription,
                    "Очікуємо підтвердження збережених даних будинку.",
                );
            }
        }

        let Some(all_lines) = state.get("lines").and_then(Value::as_array) else {
            return failed_lookup("Постачальник ще не підтвердив лінії живлення.");
        };
        let preferred_line_id = options
            .preferred_line_id
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let candidates: Vec<&Value> = match preferred_line_id {
            None => all_lines.iter().collect(),
            Some(target_line) => all_lines
                .iter()
                .filter(|line| json_text(line, "id").as_deref() == Some(target_line))
                .collect(),
        };

        if preferred_line_id.is_some() && candidates.len() != 1 {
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
            let selected_schedule_available = preferred_line_id.is_some()
                && matches!(availability.as_deref(), Some("unknown" | "unavailable"))
                && matches!(
                    reason.as_deref(),
                    Some("group_not_reported" | "schedule_not_published")
                )
                && candidates
                    .first()
                    .is_some_and(|line| has_current_selected_line_schedule(line, options.now_utc));
            if availability.as_deref() != Some("available") && !selected_schedule_available {
                return waiting_lookup(subscription, "Погодинний графік будинку поки недоступний.");
            }
        }

        let mut groups: HashMap<String, Option<String>> = HashMap::new();
        let mut line_groups: Vec<(Option<String>, String)> = Vec::with_capacity(candidates.len());
        for line in &candidates {
            if let Some(schedule) = line.as_object().and_then(|o| o.get("schedule")) {
                if json_bool(schedule, "context_only", false) {
                    return waiting_lookup(
                        subscription,
                        "Графік лінії зараз має лише довідковий характер.",
                    );
                }
            }
            let Some(line_obj) = line.as_object() else {
                return failed_lookup("Не визначено групу однієї з ліній живлення.");
            };
            let Some(group_val) = line_obj.get("group") else {
                return failed_lookup("Не визначено групу однієї з ліній живлення.");
            };
            if !(group_val.is_string() || group_val.is_null()) {
                return failed_lookup("Не визначено групу однієї з ліній живлення.");
            }
            let group = json_text(line, "group").unwrap_or_default();
            if group.trim().is_empty() {
                return waiting_lookup(
                    subscription,
                    "Постачальник ще не підтвердив групу однієї з ліній живлення.",
                );
            }
            groups
                .entry(group.clone())
                .or_insert_with(|| json_text(line, "group_name"));
            line_groups.push((json_text(line, "id"), group));
        }

        let normalized_preferred = options
            .preferred_group_key
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| {
                if p.len() >= 3 && p.get(..3).is_some_and(|h| h.eq_ignore_ascii_case("GPV")) {
                    p.to_ascii_uppercase()
                } else {
                    format!("GPV{p}")
                }
            });

        let preferred = normalized_preferred.as_deref().and_then(|norm| {
            let raw_pref = options.preferred_group_key.map(str::trim).unwrap_or("");
            groups
                .keys()
                .find(|key| key.eq_ignore_ascii_case(norm) || key.eq_ignore_ascii_case(raw_pref))
                .cloned()
        });

        let selected_lines: &[(Option<String>, String)] = if preferred_line_id.is_some() {
            &line_groups
        } else {
            &[]
        };
        let all_lines_count = i32::try_from(all_lines.len()).unwrap_or(i32::MAX);
        if selected_lines.len() == 1
            && (options.line_selection_needs_confirmation
                || (options.previous_line_count > 0
                    && options.previous_line_count != all_lines_count))
        {
            if let (Some(norm), Some((_, line_group))) =
                (normalized_preferred.as_deref(), selected_lines.first())
            {
                if line_group != norm {
                    return DtekAddressLookupResult {
                        disposition: DtekAddressLookupDisposition::Waiting,
                        requires_line_selection: true,
                        error: Some(
                            "Перелік ліній будинку змінився; перевірте вибір лінії в налаштуваннях адреси."
                                .to_owned(),
                        ),
                        ..DtekAddressLookupResult::default()
                    };
                }
            }
        }

        if groups.len() > 1 && preferred.is_none() && selected_lines.is_empty() {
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

        let selected_group_key = if let Some((_, g)) = selected_lines.first() {
            g.clone()
        } else if let Some(p) = preferred {
            p
        } else if let Some(only) = groups.keys().next() {
            only.clone()
        } else {
            return waiting_lookup(
                subscription,
                "Постачальник ще не підтвердив групу живлення цього будинку.",
            );
        };

        let matching_lines: Vec<&(Option<String>, String)> = line_groups
            .iter()
            .filter(|(_, g)| *g == selected_group_key)
            .collect();
        let line_id = if selected_lines.len() == 1 {
            selected_lines.first().and_then(|(id, _)| id.clone())
        } else if matching_lines.len() == 1 {
            matching_lines.first().and_then(|(id, _)| id.clone())
        } else {
            None
        };

        let mut sub_type = json_trimmed_text(outage, "sub_type");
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
            if let Some(compat) = subscription
                .telegram_compat
                .as_ref()
                .filter(|c| c.version == 1 && c.verified)
            {
                sub_type = compat
                    .outage_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        }

        let start = json_trimmed_text(outage, "start_text");
        let end = json_trimmed_text(outage, "end_text");
        let updated = json_trimmed_text(outage, "source_update")
            .or_else(|| json_trimmed_text(state, "source_update"));
        let outage_info = format_outage_info(
            sub_type.as_deref(),
            start.as_deref(),
            end.as_deref(),
            updated.as_deref(),
        );

        DtekAddressLookupResult {
            success: true,
            group_label: Some(legacy_group_label(&selected_group_key)),
            group_key: Some(selected_group_key),
            line_id,
            line_count: all_lines_count,
            requires_line_selection: false,
            group_not_reported: false,
            disposition: if retained {
                DtekAddressLookupDisposition::Retained
            } else {
                DtekAddressLookupDisposition::Normal
            },
            outage_sub_type: sub_type,
            outage_start_date: start,
            outage_end_date: end,
            outage_update_timestamp: updated,
            outage_info,
            error: None,
            data_status: None,
        }
    }

    /// Fills a missing selected-group day in `region` from this exact, confirmed house line
    /// (`DtekDataApiScheduleAdapter.AddressSchedule.cs`).
    pub fn with_address_schedule(
        region: &DtekDataApiRegionSchedule,
        personal: &DtekDataApiSubscription,
        lookup: &DtekAddressLookupResult,
        now_utc: Option<DateTime<Utc>>,
    ) -> DtekDataApiRegionSchedule {
        let Some(group_key) = lookup.group_key.as_deref().filter(|g| !g.trim().is_empty()) else {
            return region.clone();
        };
        if region.is_stale
            || personal.is_stale
            || !personal.enabled
            || !personal.monitoring_active
            || personal.data_status.as_ref().map(|d| d.status.as_str()) != Some("current")
            || region.source_id != personal.source_id
            || !lookup.success
            || lookup.disposition != DtekAddressLookupDisposition::Normal
            || !region.fact.is_object()
            || !region.preset.is_object()
        {
            return region.clone();
        }

        let Some(state) = personal.state.as_ref().filter(|v| v.is_object()) else {
            return region.clone();
        };
        let Some(address) = state.get("address").filter(|v| v.is_object()) else {
            return region.clone();
        };
        if (
            json_text(address, "source_id").as_deref(),
            json_text(address, "settlement").as_deref(),
            json_text(address, "street").as_deref(),
            json_text(address, "building").as_deref(),
        ) != (
            Some(personal.source_id.as_str()),
            Some(personal.settlement.as_str()),
            Some(personal.street.as_str()),
            Some(personal.building.as_str()),
        ) {
            return region.clone();
        }

        let Some(lines) = state.get("lines").and_then(Value::as_array) else {
            return region.clone();
        };
        let lookup_line_id = lookup.line_id.as_deref().filter(|s| !s.trim().is_empty());
        let selected: Vec<&Value> = lines
            .iter()
            .filter(|line| {
                json_text(line, "group").as_deref() == Some(group_key)
                    && lookup_line_id.is_none_or(|id| json_text(line, "id").as_deref() == Some(id))
            })
            .collect();
        if selected.len() != 1 {
            return region.clone();
        }
        let Some(selected_line) = selected.first() else {
            return region.clone();
        };
        let Some(schedule) = selected_line.get("schedule").filter(|v| v.is_object()) else {
            return region.clone();
        };
        if json_bool(schedule, "context_only", false) {
            return region.clone();
        }
        let Some(days) = schedule.get("days").and_then(Value::as_object) else {
            return region.clone();
        };

        let today = utc_to_local_date(now_utc.unwrap_or_else(Utc::now), KYIV_TZ);
        let tomorrow = today + Duration::days(1);

        let mut fact_obj = region.fact.as_object().cloned().unwrap_or_default();
        let mut data_obj = fact_obj
            .get("data")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let mut changed = false;
        for (day_name, day_val) in days {
            if !day_name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(epoch) = day_name.parse::<i64>() else {
                continue;
            };
            if epoch <= 0 {
                continue;
            }
            let Some(dt_utc) = DateTime::<Utc>::from_timestamp(epoch, 0) else {
                continue;
            };
            let date = utc_to_local_date(dt_utc, KYIV_TZ);
            if date != today && date != tomorrow {
                continue;
            }
            let expected_date = date.format("%Y-%m-%d").to_string();
            if json_text(day_val, "date").as_deref() != Some(expected_date.as_str()) {
                continue;
            }
            let Some(hours) = day_val.get("hours").and_then(Value::as_object) else {
                continue;
            };
            if !is_valid_24_hour_map(hours) {
                continue;
            }

            let existing_group_nonempty = data_obj
                .get(day_name)
                .and_then(Value::as_object)
                .and_then(|g| g.get(group_key))
                .and_then(Value::as_object)
                .is_some_and(|h| !h.is_empty());
            if existing_group_nonempty {
                continue;
            }

            let groups_entry = data_obj
                .entry(day_name.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(groups_map) = groups_entry.as_object_mut() {
                groups_map.insert(group_key.to_owned(), Value::Object(hours.clone()));
                changed = true;
            }
        }

        if !changed {
            return region.clone();
        }

        fact_obj.insert("data".to_owned(), Value::Object(data_obj));
        let mut preset_obj = region.preset.as_object().cloned().unwrap_or_default();
        for field in ["time_type", "time_zone"] {
            if !preset_obj.get(field).is_some_and(Value::is_object) {
                if let Some(val) = schedule.get(field).filter(|v| v.is_object()) {
                    preset_obj.insert(field.to_owned(), val.clone());
                }
            }
        }

        DtekDataApiRegionSchedule {
            source_id: region.source_id.clone(),
            region: region.region.clone(),
            affiliation: region.affiliation.clone(),
            source_url: region.source_url.clone(),
            // Snapshot ID & observation time belong strictly to the original regional snapshot.
            snapshot_id: 0,
            observed_at: String::new(),
            last_checked_at: region.last_checked_at.clone(),
            schedule_source: region.schedule_source.clone(),
            is_stale: region.is_stale,
            messages: region.messages.clone(),
            fact: Value::Object(fact_obj),
            preset: Value::Object(preset_obj),
        }
    }
}

fn source_observation(region: &DtekDataApiRegionSchedule) -> Option<DataApiSnapshotObservation> {
    if region.snapshot_id <= 0 {
        return None;
    }
    let observed_at_utc = parse_explicit_zone_timestamp(&region.observed_at);
    Some(DataApiSnapshotObservation {
        snapshot_id: region.snapshot_id,
        observed_at_utc,
    })
}

fn parse_explicit_zone_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.contains('T') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let has_zone = bytes.last() == Some(&b'Z')
        || (bytes.len() >= 6
            && matches!(bytes.get(bytes.len() - 6), Some(b'+' | b'-'))
            && bytes.get(bytes.len() - 3) == Some(&b':'));
    if !has_zone {
        return None;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn has_current_selected_line_schedule(line: &Value, now_utc: Option<DateTime<Utc>>) -> bool {
    let Some(schedule) = line.get("schedule").filter(|v| v.is_object()) else {
        return false;
    };
    if json_bool(schedule, "context_only", false) {
        return false;
    }
    let Some(days) = schedule.get("days").and_then(Value::as_object) else {
        return false;
    };
    let today = utc_to_local_date(now_utc.unwrap_or_else(Utc::now), KYIV_TZ)
        .format("%Y-%m-%d")
        .to_string();
    days.values().any(|day| {
        json_text(day, "date").as_deref() == Some(today.as_str())
            && day
                .get("hours")
                .and_then(Value::as_object)
                .is_some_and(|hours| !hours.is_empty())
    })
}

fn is_valid_24_hour_map(hours: &Map<String, Value>) -> bool {
    if hours.len() != 24 {
        return false;
    }
    let mut seen = HashSet::with_capacity(24);
    for (k, v) in hours {
        let Ok(hour) = k.parse::<u32>() else {
            return false;
        };
        if !(1..=24).contains(&hour) || hour.to_string() != *k || !seen.insert(hour) {
            return false;
        }
        let Some(token) = v.as_str() else {
            return false;
        };
        if !matches!(
            token,
            "yes" | "no" | "first" | "second" | "maybe" | "mfirst" | "msecond"
        ) {
            return false;
        }
    }
    true
}

fn is_strict_gpv(value: &str) -> bool {
    STRICT_GPV_RE.as_ref().is_some_and(|re| re.is_match(value))
}

fn legacy_group_label(group: &str) -> String {
    if let Some(caps) = GPV_LABEL_RE.as_ref().and_then(|re| re.captures(group)) {
        if let (Some(major), Some(minor)) = (caps.name("major"), caps.name("minor")) {
            return format!("Група {}.{}", major.as_str(), minor.as_str());
        }
    }
    group.to_owned()
}

fn reference_lookup(
    group: &str,
    line_id: Option<&str>,
    requires_selection: bool,
) -> DtekAddressLookupResult {
    DtekAddressLookupResult {
        success: true,
        disposition: DtekAddressLookupDisposition::ReferenceOnly,
        line_id: line_id.map(str::to_owned),
        requires_line_selection: requires_selection,
        group_key: Some(group.to_owned()),
        group_label: Some(format!("{} (довідковий графік)", legacy_group_label(group))),
        ..DtekAddressLookupResult::default()
    }
}

fn failed_lookup(message: &str) -> DtekAddressLookupResult {
    DtekAddressLookupResult {
        success: false,
        error: Some(message.to_owned()),
        ..DtekAddressLookupResult::default()
    }
}

fn waiting_lookup(
    subscription: &DtekDataApiSubscription,
    message: &str,
) -> DtekAddressLookupResult {
    DtekAddressLookupResult {
        success: false,
        error: Some(message.to_owned()),
        disposition: if subscription.schedule_fallback.is_none() {
            DtekAddressLookupDisposition::Waiting
        } else {
            DtekAddressLookupDisposition::ReferenceOnly
        },
        ..DtekAddressLookupResult::default()
    }
}

fn json_bool(element: &Value, field: &str, fallback: bool) -> bool {
    element
        .as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_bool)
        .unwrap_or(fallback)
}

fn json_text(element: &Value, field: &str) -> Option<String> {
    let val = element.as_object()?.get(field)?;
    if let Some(s) = val.as_str() {
        Some(s.to_owned())
    } else if val.is_number() {
        Some(val.to_string())
    } else {
        None
    }
}

fn json_trimmed_text(element: &Value, field: &str) -> Option<String> {
    let text = json_text(element, field)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn format_outage_info(
    sub_type: Option<&str>,
    start: Option<&str>,
    end: Option<&str>,
    updated: Option<&str>,
) -> Option<String> {
    let sub_empty = sub_type.is_none_or(|s| s.trim().is_empty());
    let start_empty = start.is_none_or(|s| s.trim().is_empty());
    let end_empty = end.is_none_or(|s| s.trim().is_empty());
    if sub_empty && start_empty && end_empty {
        return None;
    }

    let mut parts = Vec::new();
    if let Some(st) = sub_type.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(st.to_owned());
    }
    if !start_empty || !end_empty {
        let s = start.map(str::trim).unwrap_or("");
        let e = end.map(str::trim).unwrap_or("");
        let joined = format!("{s} - {e}");
        let cleaned = joined.trim().trim_matches('-').trim();
        parts.push(cleaned.to_owned());
    }
    if let Some(u) = updated.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("Оновлено: {u}"));
    }
    Some(parts.join("; "))
}

fn find_case_insensitive<'a, V>(map: &'a HashMap<String, V>, key: &str) -> Option<&'a V> {
    if let Some(v) = map.get(key) {
        return Some(v);
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtek_core::models::data_api::{DtekDataApiCatalogPresence, DtekDataApiDataStatus};
    use dtek_core::time::local_day_epoch;

    fn sample_state(groups: &[&str]) -> Value {
        let lines: Vec<Value> = groups
            .iter()
            .enumerate()
            .map(|(idx, g)| {
                json!({
                    "id": (idx + 1).to_string(),
                    "group": g,
                    "group_name": "Група 1.1",
                    "schedule": {}
                })
            })
            .collect();
        json!({
            "address_available": true,
            "schedule_applicable": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "вул. Ліс, Озеро",
                "building": "1-А/2"
            },
            "lines": lines,
            "outage": {
                "sub_type": "Планові роботи",
                "start_text": "10:00",
                "end_text": "12:00",
                "source_update": "09:59"
            }
        })
    }

    fn sample_subscription(state: Value) -> DtekDataApiSubscription {
        DtekDataApiSubscription {
            id: 17,
            user_subscription_id: 17,
            source_id: "dtek-kyiv".to_owned(),
            settlement: String::new(),
            street: "вул. Ліс, Озеро".to_owned(),
            building: "1-А/2".to_owned(),
            enabled: true,
            monitoring_active: true,
            state: Some(state),
            data_status: Some(DtekDataApiDataStatus {
                status: "current".to_owned(),
                ..Default::default()
            }),
            catalog_presence: Some(DtekDataApiCatalogPresence {
                status: "present".to_owned(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn with_address_schedule_uses_kyiv_day_across_dst_boundaries() {
        for (ts, expected_day_hours) in [
            ("2026-03-28T22:30:00Z", 23i64),
            ("2026-10-24T21:30:00Z", 25i64),
        ] {
            let now = DateTime::parse_from_rfc3339(ts)
                .unwrap()
                .with_timezone(&Utc);
            let today = utc_to_local_date(now, KYIV_TZ);
            let tomorrow = today + Duration::days(1);
            let today_epoch = local_day_epoch(today, KYIV_TZ);
            let tomorrow_epoch = local_day_epoch(tomorrow, KYIV_TZ);
            assert_eq!(tomorrow_epoch - today_epoch, expected_day_hours * 3600);

            let region = DtekDataApiRegionSchedule {
                source_id: "dtek-kyiv".to_owned(),
                region: "kyiv".to_owned(),
                snapshot_id: 34,
                observed_at: "2026-11-07T14:30:00+02:00".to_owned(),
                fact: json!({ "today": today_epoch, "data": {} }),
                preset: json!({}),
                messages: json!([]),
                ..Default::default()
            };

            let mut hours = Map::new();
            for h in 1..=24 {
                hours.insert(h.to_string(), json!(if h == 1 { "no" } else { "yes" }));
            }
            let mut state = sample_state(&["GPV1.1"]);
            state["lines"][0]["schedule"] = json!({
                "context_only": false,
                "days": {
                    tomorrow_epoch.to_string(): {
                        "date": tomorrow.format("%Y-%m-%d").to_string(),
                        "hours": Value::Object(hours)
                    }
                }
            });
            let personal = sample_subscription(state);
            let lookup = DtekDataApiScheduleAdapter::to_legacy_lookup(
                &personal,
                LookupAdapterOptions {
                    now_utc: Some(now),
                    ..Default::default()
                },
            );
            assert!(lookup.success);

            let merged = DtekDataApiScheduleAdapter::with_address_schedule(
                &region,
                &personal,
                &lookup,
                Some(now),
            );
            assert_eq!(
                merged.fact["data"][tomorrow_epoch.to_string()]["GPV1.1"]["1"].as_str(),
                Some("no")
            );
            assert_eq!(merged.snapshot_id, 0);
            assert!(merged.observed_at.is_empty());
        }
    }

    #[test]
    fn unverified_building_details_are_deferred_without_a_regional_error() {
        let mut state = sample_state(&["GPV1.1"]);
        state["outage"] = json!({});
        let sub = sample_subscription(state);
        let lookup = DtekDataApiScheduleAdapter::to_legacy_lookup(&sub, Default::default());
        assert!(!lookup.success && lookup.is_deferred());
        assert!(lookup.outage_info.is_none());
    }

    #[test]
    fn renumbered_line_triggers_confirmation_and_falls_back_to_reference() {
        let sub = sample_subscription(sample_state(&["GPV2.1", "GPV1.1"]));
        let result = DtekDataApiScheduleAdapter::to_legacy_publication_lookup(
            &sub,
            LookupAdapterOptions {
                preferred_group_key: Some("GPV1.1"),
                preferred_line_id: Some("1"),
                allow_saved_group_fallback: true,
                previous_line_count: 1,
                line_selection_needs_confirmation: false,
                now_utc: None,
            },
        );
        assert!(result.success);
        assert_eq!(
            result.disposition,
            DtekAddressLookupDisposition::ReferenceOnly
        );
        assert!(result.requires_line_selection);
        assert_eq!(result.group_key.as_deref(), Some("GPV1.1"));
        assert!(result.outage_info.is_none());
    }
}
