use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::{Map, Value};

/// Lightweight snapshot view used for schedule-image and schedule-last-change analysis.
#[derive(Debug, Clone)]
pub struct ScheduleSnapshotRecord {
    pub entry_id: i64,
    pub captured_at_utc: DateTime<Utc>,
    pub region_id: String,
    pub subscription_id: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub group_key: String,
    pub schedule_json: String,
}

#[derive(Debug, Clone)]
pub struct DayScheduleAnalysisResult {
    pub day_epoch: i64,
    pub considered_snapshots: usize,
    pub first_observed_at_utc: Option<DateTime<Utc>>,
    pub latest_observed_at_utc: Option<DateTime<Utc>>,
    pub last_changed_at_utc: Option<DateTime<Utc>>,
    pub last_changed_entry_id: Option<i64>,
    pub latest_observed_snapshot: Option<ScheduleSnapshotRecord>,
    pub last_changed_snapshot: Option<ScheduleSnapshotRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayScheduleGroupInfo {
    pub group_key: String,
    pub group_label: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DayScheduleSlotInfo {
    pub slot_key: String,
    pub label: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub state: String,
    pub state_label: Option<String>,
    pub is_outage: bool,
    pub is_possible_outage: bool,
}

pub fn try_resolve_day_selector(day: Option<&str>) -> Option<&'static str> {
    let normalized = match day {
        None => "today",
        Some(raw) if raw.trim().is_empty() => "today",
        Some(raw) => raw.trim(),
    };
    if normalized.eq_ignore_ascii_case("today") {
        Some("today")
    } else if normalized.eq_ignore_ascii_case("tomorrow") {
        Some("tomorrow")
    } else {
        None
    }
}

pub fn is_selected_day_schedule_unavailable(error: &str) -> bool {
    if error.trim().is_empty() {
        return false;
    }
    let lower = error.to_ascii_lowercase();
    lower.contains("schedule is not available in latest snapshot")
        || lower.contains("no snapshots with selected day data were found")
}

/// Resolves IANA or Windows timezone aliases (`Europe/Kyiv`, `Europe/Kiev`, `FLE Standard Time`).
pub fn resolve_response_timezone(configured_id: Option<&str>) -> Tz {
    let raw = configured_id.map(str::trim).unwrap_or("");
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("Europe/Kyiv")
        || raw.eq_ignore_ascii_case("Europe/Kiev")
        || raw.eq_ignore_ascii_case("FLE Standard Time")
    {
        return chrono_tz::Europe::Kyiv;
    }
    if raw.eq_ignore_ascii_case("UTC") || raw.eq_ignore_ascii_case("Etc/UTC") {
        return chrono_tz::UTC;
    }
    raw.parse::<Tz>().unwrap_or(chrono_tz::Europe::Kyiv)
}

pub fn format_utc_roundtrip(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, false)
        .replace('Z', "+00:00")
}

pub fn format_in_timezone(value: Option<DateTime<Utc>>, tz: Tz) -> Option<String> {
    value.map(|dt| {
        dt.with_timezone(&tz)
            .to_rfc3339_opts(SecondsFormat::Nanos, false)
    })
}

pub fn try_resolve_day_epoch(
    schedule_json: &str,
    day_selector: &str,
    tz: Tz,
    now: DateTime<Utc>,
) -> Result<i64, String> {
    if schedule_json.trim().is_empty() {
        return Err("Schedule JSON is empty.".to_string());
    }

    let root: Value = serde_json::from_str(schedule_json)
        .map_err(|_| "Schedule data is unreadable.".to_string())?;

    let days = root.as_object().and_then(|obj| {
        obj.get("fact")
            .and_then(Value::as_object)
            .and_then(|f| f.get("data"))
            .and_then(Value::as_object)
            .or_else(|| obj.get("daySchedules").and_then(Value::as_object))
    });

    let today_local: NaiveDate = now.with_timezone(&tz).date_naive();
    let requested_date = if day_selector == "tomorrow" {
        today_local
            .succ_opt()
            .ok_or_else(|| "Tomorrow schedule is not available in latest snapshot.".to_string())?
    } else {
        today_local
    };

    if let Some(days_map) = days {
        let mut matching: Vec<i64> = days_map
            .keys()
            .filter_map(|k| {
                if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let epoch = k.parse::<i64>().ok()?;
                if epoch <= 0 {
                    return None;
                }
                let dt = tz.timestamp_opt(epoch, 0).single()?;
                if dt.date_naive() == requested_date {
                    Some(epoch)
                } else {
                    None
                }
            })
            .collect();
        matching.sort_unstable();
        if let Some(&epoch) = matching.first() {
            return Ok(epoch);
        }
    }

    Err(if day_selector == "tomorrow" {
        "Tomorrow schedule is not available in latest snapshot.".to_string()
    } else {
        "Today schedule is not available in latest snapshot.".to_string()
    })
}

pub fn try_build_day_schedule_fingerprint(
    schedule_json: &str,
    group_key: &str,
    day_epoch: i64,
) -> Option<String> {
    if schedule_json.trim().is_empty() || group_key.trim().is_empty() || day_epoch <= 0 {
        return None;
    }

    let root: Value = serde_json::from_str(schedule_json).ok()?;
    let (day_schedule, effective_group_key) = get_day_schedule(&root, day_epoch, group_key)?;
    let slot_keys = resolve_ordered_slot_keys(&root, day_schedule);
    if slot_keys.is_empty() {
        return None;
    }

    let mut out = String::new();
    out.push_str("group:");
    out.push_str(effective_group_key.trim());
    out.push_str("|day:");
    out.push_str(&day_epoch.to_string());
    out.push('|');

    for slot_key in &slot_keys {
        let state = read_string_property(day_schedule, slot_key)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "unknown".to_string());
        out.push_str(slot_key);
        out.push(':');
        out.push_str(&state);
        out.push(';');
    }

    Some(out)
}

pub fn try_analyze_day_schedule_snapshots(
    snapshots: &[ScheduleSnapshotRecord],
    day_selector: &str,
    tz: Tz,
    now: DateTime<Utc>,
) -> Result<DayScheduleAnalysisResult, String> {
    let Some(latest_snapshot) = snapshots.last() else {
        return Err("No snapshots found.".to_string());
    };

    let day_epoch = try_resolve_day_epoch(&latest_snapshot.schedule_json, day_selector, tz, now)?;

    if try_build_day_schedule_fingerprint(
        &latest_snapshot.schedule_json,
        &latest_snapshot.group_key,
        day_epoch,
    )
    .is_none()
    {
        return Err(if day_selector == "tomorrow" {
            "Tomorrow schedule is not available in latest snapshot.".to_string()
        } else {
            "Today schedule is not available in latest snapshot.".to_string()
        });
    }

    let mut considered_snapshots = 0usize;
    let mut first_observed_at_utc: Option<DateTime<Utc>> = None;
    let mut latest_observed_at_utc: Option<DateTime<Utc>> = None;
    let mut last_changed_at_utc: Option<DateTime<Utc>> = None;
    let mut last_changed_entry_id: Option<i64> = None;
    let mut latest_observed_snapshot: Option<ScheduleSnapshotRecord> = None;
    let mut last_changed_snapshot: Option<ScheduleSnapshotRecord> = None;
    let mut previous_fingerprint: Option<String> = None;

    for snapshot in snapshots {
        let Some(fingerprint) = try_build_day_schedule_fingerprint(
            &snapshot.schedule_json,
            &snapshot.group_key,
            day_epoch,
        ) else {
            continue;
        };

        considered_snapshots += 1;
        if first_observed_at_utc.is_none() {
            first_observed_at_utc = Some(snapshot.captured_at_utc);
        }
        latest_observed_at_utc = Some(snapshot.captured_at_utc);
        latest_observed_snapshot = Some(snapshot.clone());

        match &previous_fingerprint {
            None => {
                previous_fingerprint = Some(fingerprint);
            }
            Some(prev) if prev == &fingerprint => {}
            Some(_) => {
                previous_fingerprint = Some(fingerprint);
                last_changed_at_utc = Some(snapshot.captured_at_utc);
                last_changed_entry_id = Some(snapshot.entry_id);
                last_changed_snapshot = Some(snapshot.clone());
            }
        }
    }

    if considered_snapshots == 0 || latest_observed_snapshot.is_none() {
        return Err("No snapshots with selected day data were found for this subscription.".into());
    }

    Ok(DayScheduleAnalysisResult {
        day_epoch,
        considered_snapshots,
        first_observed_at_utc,
        latest_observed_at_utc,
        last_changed_at_utc,
        last_changed_entry_id,
        latest_observed_snapshot,
        last_changed_snapshot,
    })
}

pub fn normalize_schedule_json_for_rendering(
    schedule_json: &str,
    fallback_group_key: &str,
) -> String {
    if schedule_json.trim().is_empty() {
        return schedule_json.to_string();
    }

    let Ok(mut root) = serde_json::from_str::<Value>(schedule_json) else {
        return schedule_json.to_string();
    };

    if let Some(root_obj) = root.as_object_mut() {
        let has_fact = root_obj.get("fact").is_some_and(Value::is_object);
        let has_preset = root_obj.get("preset").is_some_and(Value::is_object);
        if has_fact && has_preset {
            if let Some(preset_obj) = root_obj.get_mut("preset").and_then(Value::as_object_mut) {
                if !preset_obj.get("days_mini").is_some_and(Value::is_object) {
                    preset_obj.insert("days_mini".to_string(), ukrainian_day_mini_labels());
                }
                if !preset_obj.get("days").is_some_and(Value::is_object) {
                    preset_obj.insert("days".to_string(), ukrainian_day_full_labels());
                }
            }
            return serde_json::to_string(&root).unwrap_or_else(|_| schedule_json.to_string());
        }
    }

    let Some(day_schedules) = root.get("daySchedules").and_then(Value::as_object) else {
        return schedule_json.to_string();
    };

    let group_key = read_string_property(&root, "groupKey")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_group_key.trim().to_string());
    if group_key.is_empty() {
        return schedule_json.to_string();
    }

    let mut epochs: Vec<i64> = day_schedules
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .filter(|&e| e > 0)
        .collect();
    epochs.sort_unstable();
    epochs.dedup();
    let Some(&first_epoch) = epochs.first() else {
        return schedule_json.to_string();
    };

    let mut today_epoch = read_epoch(&root, "todayEpoch")
        .or_else(|| read_epoch(&root, "today"))
        .unwrap_or(first_epoch);
    if !epochs.contains(&today_epoch) {
        today_epoch = first_epoch;
    }

    let mut fact_data = Map::new();
    for (day_name, day_val) in day_schedules {
        if day_val.is_object() {
            let mut per_group = Map::new();
            per_group.insert(group_key.clone(), day_val.clone());
            fact_data.insert(day_name.clone(), Value::Object(per_group));
        }
    }

    let group_label = read_string_property(&root, "groupLabel");
    let update_timestamp = read_string_property(&root, "updateTimestamp");

    let mut sch_names = Map::new();
    sch_names.insert(
        group_key,
        group_label.map(Value::String).unwrap_or(Value::Null),
    );

    let mut preset = Map::new();
    preset.insert("sch_names".to_string(), Value::Object(sch_names));
    preset.insert("days_mini".to_string(), ukrainian_day_mini_labels());
    preset.insert("days".to_string(), ukrainian_day_full_labels());
    if let Some(tz_slots) = root.get("timeZoneSlots").filter(|v| v.is_object()) {
        preset.insert("time_zone".to_string(), tz_slots.clone());
    }
    if let Some(time_types) = root.get("timeTypes").filter(|v| v.is_object()) {
        preset.insert("time_type".to_string(), time_types.clone());
    }

    let mut fact = Map::new();
    fact.insert("today".to_string(), Value::from(today_epoch));
    fact.insert(
        "update".to_string(),
        update_timestamp.map(Value::String).unwrap_or(Value::Null),
    );
    fact.insert("data".to_string(), Value::Object(fact_data));

    let mut normalized = Map::new();
    normalized.insert("fact".to_string(), Value::Object(fact));
    normalized.insert("preset".to_string(), Value::Object(preset));

    serde_json::to_string(&Value::Object(normalized)).unwrap_or_else(|_| schedule_json.to_string())
}

pub fn build_day_schedule_group_info(
    snapshot: Option<&ScheduleSnapshotRecord>,
    day_epoch: i64,
) -> Option<DayScheduleGroupInfo> {
    let snapshot = snapshot?;
    let mut group_key = snapshot.group_key.trim().to_string();
    let mut group_label: Option<String> = None;

    if let Ok(root) = serde_json::from_str::<Value>(&snapshot.schedule_json) {
        if group_key.is_empty() {
            if let Some(gk) = read_string_property(&root, "groupKey") {
                group_key = gk.trim().to_string();
            }
        }
        if group_key.is_empty() && day_epoch > 0 {
            if let Some(first_key) = root
                .get("fact")
                .and_then(|f| f.get("data"))
                .and_then(|d| d.get(day_epoch.to_string()))
                .and_then(Value::as_object)
                .and_then(|obj| obj.keys().find(|k| !k.trim().is_empty()))
            {
                group_key = first_key.trim().to_string();
            }
        }

        group_label = read_string_property(&root, "groupLabel")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if group_label.is_none() && !group_key.is_empty() {
            group_label = root
                .get("preset")
                .and_then(|p| p.get("sch_names"))
                .and_then(|n| read_string_property(n, &group_key))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
    }

    if group_key.is_empty() {
        return None;
    }

    let resolved_label = group_label.unwrap_or_else(|| build_fallback_group_label(&group_key));
    Some(DayScheduleGroupInfo {
        group_key,
        group_label: resolved_label,
    })
}

pub fn build_day_schedule_slots(
    snapshot: Option<&ScheduleSnapshotRecord>,
    day_epoch: i64,
) -> Vec<DayScheduleSlotInfo> {
    let Some(snapshot) = snapshot else {
        return Vec::new();
    };
    if day_epoch <= 0 || snapshot.schedule_json.trim().is_empty() {
        return Vec::new();
    }

    let Ok(root) = serde_json::from_str::<Value>(&snapshot.schedule_json) else {
        return Vec::new();
    };
    let Some((day_schedule, _)) = get_day_schedule(&root, day_epoch, &snapshot.group_key) else {
        return Vec::new();
    };
    let slot_keys = resolve_ordered_slot_keys(&root, day_schedule);
    if slot_keys.is_empty() {
        return Vec::new();
    }

    let mut result = Vec::with_capacity(slot_keys.len());
    for slot_key in slot_keys {
        let state = read_string_property(day_schedule, &slot_key)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "unknown".to_string());
        let state_label = resolve_slot_state_label(&root, &state);
        let (label, start, end) = resolve_slot_time_window(&root, &slot_key);
        let (is_outage, is_possible_outage) = classify_outage_state(&state);
        result.push(DayScheduleSlotInfo {
            slot_key,
            label,
            start,
            end,
            state,
            state_label,
            is_outage,
            is_possible_outage,
        });
    }
    result
}

pub fn build_address_label(region_name: &str, city: &str, street: &str, house: &str) -> String {
    let mut parts = Vec::new();
    if !region_name.trim().is_empty() {
        parts.push(region_name.trim().to_string());
    }
    if !city.trim().is_empty() {
        parts.push(city.trim().to_string());
    }
    let street_house = format!("{} {}", street.trim(), house.trim())
        .trim()
        .to_string();
    if !street_house.is_empty() {
        parts.push(street_house);
    }
    parts.join(", ")
}

pub fn sanitize_file_name_part(value: Option<&str>, max_length: usize) -> String {
    let normalized = value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("item");

    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        let is_invalid = ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        out.push(if is_invalid { '-' } else { ch });
    }

    let trimmed = out.trim_matches('-');
    let sanitized = if trimmed.is_empty() { "item" } else { trimmed };
    sanitized.chars().take(max_length).collect()
}

fn get_day_schedule<'a>(
    root: &'a Value,
    day_epoch: i64,
    group_key: &str,
) -> Option<(&'a Value, String)> {
    let trimmed_group = group_key.trim();
    let epoch_str = day_epoch.to_string();

    if !trimmed_group.is_empty() {
        if let Some(group_node) = root
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(|d| d.get(&epoch_str))
            .and_then(|day| day.get(trimmed_group))
            .filter(|v| v.is_object())
        {
            return Some((group_node, trimmed_group.to_string()));
        }
    }

    let compact_day = root
        .get("daySchedules")
        .and_then(|d| d.get(&epoch_str))
        .filter(|v| v.is_object())?;
    let effective = read_string_property(root, "groupKey")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trimmed_group.to_string());
    Some((compact_day, effective))
}

fn resolve_ordered_slot_keys(root: &Value, day_schedule: &Value) -> Vec<String> {
    let extract_sorted = |obj: &Map<String, Value>| -> Vec<String> {
        let mut keys: Vec<String> = obj
            .keys()
            .filter(|k| !k.trim().is_empty())
            .cloned()
            .collect();
        keys.sort_by(|a, b| {
            let pa = a.parse::<i32>().unwrap_or(i32::MAX);
            let pb = b.parse::<i32>().unwrap_or(i32::MAX);
            pa.cmp(&pb).then_with(|| a.cmp(b))
        });
        keys.dedup();
        keys
    };

    if let Some(tz_obj) = root
        .get("preset")
        .and_then(|p| p.get("time_zone"))
        .and_then(Value::as_object)
    {
        let keys = extract_sorted(tz_obj);
        if !keys.is_empty() {
            return keys;
        }
    }

    if let Some(tz_obj) = root.get("timeZoneSlots").and_then(Value::as_object) {
        let keys = extract_sorted(tz_obj);
        if !keys.is_empty() {
            return keys;
        }
    }

    day_schedule
        .as_object()
        .map(extract_sorted)
        .unwrap_or_default()
}

fn read_string_property(node: &Value, name: &str) -> Option<String> {
    let prop = node.as_object()?.get(name)?;
    read_json_string_value(prop)
}

fn read_json_string_value(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(true) => Some("true".to_string()),
        Value::Bool(false) => Some("false".to_string()),
        _ => None,
    }
}

fn read_epoch(node: &Value, name: &str) -> Option<i64> {
    let prop = node.as_object()?.get(name)?;
    match prop {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn build_fallback_group_label(group_key: &str) -> String {
    let trimmed = group_key.trim();
    if trimmed.len() > 3
        && trimmed
            .get(..3)
            .is_some_and(|p| p.eq_ignore_ascii_case("GPV"))
    {
        format!("Група {}", trimmed.get(3..).unwrap_or(""))
    } else {
        trimmed.to_string()
    }
}

fn resolve_slot_state_label(root: &Value, state: &str) -> Option<String> {
    if state.trim().is_empty() {
        return None;
    }

    if let Some(label) = root
        .get("preset")
        .and_then(|p| p.get("time_type"))
        .and_then(|tt| read_string_property(tt, state))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(label);
    }

    if let Some(label) = root
        .get("timeTypes")
        .and_then(|tt| read_string_property(tt, state))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(label);
    }

    Some(
        match state {
            "yes" => "Світло є",
            "no" => "Світла немає",
            "maybe" => "Можливе відключення",
            "first" => "Світла не буде перші 30 хв.",
            "second" => "Світла не буде другі 30 хв.",
            "mfirst" => "Світла можливо не буде перші 30 хв.",
            "msecond" => "Світла можливо не буде другі 30 хв.",
            other => other,
        }
        .to_string(),
    )
}

fn resolve_slot_time_window(
    root: &Value,
    slot_key: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    if let Some(tz_node) = root
        .get("preset")
        .and_then(|p| p.get("time_zone"))
        .filter(|v| v.is_object())
    {
        if let Some(win) = extract_slot_time_window(tz_node, slot_key) {
            return win;
        }
    }
    if let Some(tz_node) = root.get("timeZoneSlots").filter(|v| v.is_object()) {
        if let Some(win) = extract_slot_time_window(tz_node, slot_key) {
            return win;
        }
    }
    (None, None, None)
}

fn extract_slot_time_window(
    tz_node: &Value,
    slot_key: &str,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let slot = tz_node.as_object()?.get(slot_key)?;
    match slot {
        Value::Array(items) => {
            let vals: Vec<String> = items
                .iter()
                .filter_map(read_json_string_value)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if vals.is_empty() {
                return None;
            }
            Some((
                vals.first().cloned(),
                vals.get(1).cloned(),
                vals.get(2).cloned(),
            ))
        }
        Value::Object(_) => {
            let label = read_string_property(slot, "label")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let start = read_string_property(slot, "start")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let end = read_string_property(slot, "end")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if label.is_none() && start.is_none() && end.is_none() {
                None
            } else {
                Some((label, start, end))
            }
        }
        _ => {
            let val = read_json_string_value(slot)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())?;
            Some((Some(val), None, None))
        }
    }
}

fn classify_outage_state(state: &str) -> (bool, bool) {
    match state {
        "no" | "first" | "second" => (true, false),
        "maybe" | "mfirst" | "msecond" => (false, true),
        _ => (false, false),
    }
}

fn ukrainian_day_mini_labels() -> Value {
    let mut map = Map::new();
    for (k, v) in [
        ("1", "Пн"),
        ("2", "Вт"),
        ("3", "Ср"),
        ("4", "Чт"),
        ("5", "Пт"),
        ("6", "Сб"),
        ("7", "Нд"),
    ] {
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    Value::Object(map)
}

fn ukrainian_day_full_labels() -> Value {
    let mut map = Map::new();
    for (k, v) in [
        ("1", "Понеділок"),
        ("2", "Вівторок"),
        ("3", "Середа"),
        ("4", "Четвер"),
        ("5", "П'ятниця"),
        ("6", "Субота"),
        ("7", "Неділя"),
    ] {
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_dst_tomorrow_calendar_day_in_kyiv() {
        let tz = resolve_response_timezone(Some("Europe/Kyiv"));
        // 2026-03-29 is spring forward in Kyiv (23-hour day).
        let today = tz
            .with_ymd_and_hms(2026, 3, 29, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let tomorrow = tz
            .with_ymd_and_hms(2026, 3, 30, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        assert_eq!(tomorrow - today, 23 * 3600);

        let now = DateTime::from_timestamp(today + 12 * 3600, 0).unwrap();
        let json = format!(
            r#"{{"fact":{{"today":{today},"data":{{"{today}":{{"GPV1.1":{{"1":"yes"}}}},"{tomorrow}":{{"GPV1.1":{{"1":"no"}}}}}}}}}}"#
        );

        assert_eq!(
            try_resolve_day_epoch(&json, "today", tz, now).unwrap(),
            today
        );
        assert_eq!(
            try_resolve_day_epoch(&json, "tomorrow", tz, now).unwrap(),
            tomorrow
        );
    }

    #[test]
    fn detects_last_change_across_snapshots() {
        let tz = resolve_response_timezone(Some("Europe/Kyiv"));
        let today = tz
            .with_ymd_and_hms(2026, 11, 9, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let now = DateTime::from_timestamp(today + 3600, 0).unwrap();

        let s1 = ScheduleSnapshotRecord {
            entry_id: 1,
            captured_at_utc: now - chrono::Duration::hours(2),
            region_id: "kyiv".into(),
            subscription_id: "owned".into(),
            city: String::new(),
            street: "Owned".into(),
            house: "1".into(),
            group_key: "GPV1.1".into(),
            schedule_json: format!(
                r#"{{"fact":{{"today":{today},"data":{{"{today}":{{"GPV1.1":{{"1":"yes"}}}}}}}}}}"#
            ),
        };
        let s2 = ScheduleSnapshotRecord {
            entry_id: 2,
            captured_at_utc: now - chrono::Duration::hours(1),
            schedule_json: format!(
                r#"{{"fact":{{"today":{today},"data":{{"{today}":{{"GPV1.1":{{"1":"no"}}}}}}}}}}"#
            ),
            ..s1.clone()
        };

        let analysis = try_analyze_day_schedule_snapshots(&[s1, s2], "today", tz, now).unwrap();
        assert_eq!(analysis.day_epoch, today);
        assert_eq!(analysis.last_changed_entry_id, Some(2));
        assert_eq!(analysis.considered_snapshots, 2);

        let slots = build_day_schedule_slots(analysis.latest_observed_snapshot.as_ref(), today);
        assert_eq!(slots.len(), 1);
        assert!(slots[0].is_outage);
        assert_eq!(slots[0].state, "no");
    }

    #[test]
    fn normalizes_compact_schedule_json_for_rendering() {
        let compact = r#"{"todayEpoch":1700000000,"groupKey":"GPV1.1","groupLabel":"Група 1.1","daySchedules":{"1700000000":{"1":"yes"}}}"#;
        let normalized = normalize_schedule_json_for_rendering(compact, "GPV1.1");
        let parsed: Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(parsed["fact"]["today"], 1700000000);
        assert_eq!(parsed["fact"]["data"]["1700000000"]["GPV1.1"]["1"], "yes");
        assert_eq!(parsed["preset"]["days"]["1"], "Понеділок");
    }
}
