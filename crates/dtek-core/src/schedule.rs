use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use chrono::{DateTime, Duration, NaiveDateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::comparers::ordinal_ignore_case_eq;
use crate::display::ScheduleCaptionBuilder;
use crate::models::{
    ChannelSubscriptionState, DayMessageState, DtekDataApiRegionSchedule, DtekDataApiSubscription,
    ScheduleReminderOccurrence,
};
use crate::regions::{source_id_for_region, supports_address_collection};
use crate::time::local_to_utc_lenient;

// ============================================================================
// ScheduleChanges (`ScheduleChanges.cs`)
// ============================================================================

/// One group's day compared against the version last published:
/// 48 previous half-hour states (`yes`, `no`, `maybe`, `unknown`) and
/// 48 change tags (`""`, `"added"`, `"removed"`, `"changed"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDayChanges {
    pub previous: Vec<String>,
    pub changes: Vec<String>,
}

impl ScheduleDayChanges {
    pub fn any(&self) -> bool {
        self.changes.iter().any(|c| !c.is_empty())
    }
}

pub struct ScheduleChangeBaseline;

impl ScheduleChangeBaseline {
    const UNAVAILABLE: &'static str = "дані графіка недоступні";
    const NO_OUTAGES: &'static str = "відключень за графіком не очікується";

    /// Computes one half-hour change classification matching `ScheduleMarkupRenderer.Change`.
    pub fn change_kind(now: &str, was: Option<&str>) -> &'static str {
        let Some(prev) = was else {
            return "";
        };
        if now == "unknown" || prev == "unknown" || now == prev {
            return "";
        }
        let outage = matches!(now, "no" | "maybe");
        let was_outage = matches!(prev, "no" | "maybe");
        if outage == was_outage {
            "changed"
        } else if outage {
            "added"
        } else {
            "removed"
        }
    }

    /// Parses 48 half-hour states from a stored `ScheduleSlotsSummary`.
    pub fn halves_from_summary(summary: Option<&str>) -> Option<Vec<String>> {
        let trimmed = summary?.trim();
        if trimmed.is_empty() || trimmed == Self::UNAVAILABLE {
            return None;
        }
        let mut halves = vec!["yes".to_string(); 48];
        if trimmed == Self::NO_OUTAGES {
            return Some(halves);
        }
        for part in trimmed.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let state = if part.starts_with("відключення:") {
                "no"
            } else if part.starts_with("можливі:") {
                "maybe"
            } else {
                return None;
            };
            let colon = part.find(':')?;
            for interval in part[colon + 1..]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (start, end) = parse_half_hour_interval(interval)?;
                if start > 1440 || end > 1440 || end <= start {
                    return None;
                }
                for half in (start / 30)..(end / 30) {
                    if let Some(cell) = halves.get_mut(half as usize) {
                        *cell = state.to_string();
                    }
                }
            }
        }
        Some(halves)
    }

    /// Compares two legacy slot summaries, ignoring current slots differing from `actual_current`.
    pub fn from_summaries(
        previous: Option<&str>,
        current: Option<&str>,
        actual_current: Option<&[String]>,
    ) -> Option<ScheduleDayChanges> {
        let before = Self::halves_from_summary(previous)?;
        let now = Self::halves_from_summary(current)?;
        Self::compare(&before, &now, actual_current)
    }

    /// Extracts every group's 48 half-hour states for `day_epoch` from a schedule JSON value
    /// (`CustomScheduleHtmlRenderer.ReadDayHalves`).
    pub fn read_day_halves(
        schedule: &Value,
        day_epoch: i64,
        group_key: Option<&str>,
    ) -> BTreeMap<String, Vec<String>> {
        let mut result = BTreeMap::new();
        let day_key = day_epoch.to_string();
        let Some(day) = schedule
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(|d| d.get(&day_key))
            .and_then(Value::as_object)
        else {
            return result;
        };
        let entries = read_time_entries(schedule.get("preset"));
        for (name, val) in day {
            if val.is_object() && group_key.is_none_or(|gk| gk == name) {
                result.insert(name.clone(), read_half_hour_states(val, &entries));
            }
        }
        result
    }

    /// Compares two full schedule JSON strings for `day_epoch`.
    pub fn from_schedules(
        previous_json: &str,
        current_json: &str,
        day_epoch: i64,
    ) -> BTreeMap<String, ScheduleDayChanges> {
        let Ok(prev_val) = serde_json::from_str::<Value>(previous_json) else {
            return BTreeMap::new();
        };
        let Ok(curr_val) = serde_json::from_str::<Value>(current_json) else {
            return BTreeMap::new();
        };
        let before = Self::read_day_halves(&prev_val, day_epoch, None);
        let now = Self::read_day_halves(&curr_val, day_epoch, None);
        let mut result = BTreeMap::new();
        for (group, halves) in now {
            if let Some(prev_halves) = before.get(&group) {
                if let Some(changes) = Self::compare(prev_halves, &halves, None) {
                    result.insert(group, changes);
                }
            }
        }
        result
    }

    /// Computes schedule changes against the last confirmed publication (`ScheduleChangeBaseline.ForPublication`).
    pub fn for_publication(
        previous: Option<&DayMessageState>,
        current: &BTreeMap<String, Vec<String>>,
        group_key: Option<&str>,
        current_summary: Option<&str>,
        group_changed: bool,
    ) -> Option<BTreeMap<String, ScheduleDayChanges>> {
        let prev = previous?;
        if prev.message_id <= 0
            && prev
                .advance_no_outages_notification_hash
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            return None;
        }
        if let Some(gk) = group_key {
            let different_group = if prev.published_group_key.trim().is_empty() {
                group_changed
            } else {
                !ordinal_ignore_case_eq(&prev.published_group_key, gk)
            };
            if different_group {
                return None;
            }
        }

        let published = read_group_values(&prev.published_schedule_halves_json);
        let current_group_summaries = if published.is_none() && group_key.is_none() {
            current_summary.and_then(read_group_values)
        } else {
            None
        };
        let previous_group_summaries = if published.is_none() && group_key.is_none() {
            read_group_values(&prev.group_schedule_summaries_json)
        } else {
            None
        };

        let mut result = BTreeMap::new();
        for (group, halves) in current {
            let changes = if let Some(ref pub_map) = published {
                Self::decode(pub_map.get(group).map(String::as_str))
                    .and_then(|before| Self::compare(&before, halves, None))
            } else {
                let prev_sum = if group_key.is_none() {
                    previous_group_summaries
                        .as_ref()
                        .and_then(|m| m.get(group))
                        .map(String::as_str)
                } else {
                    Some(prev.schedule_slots_summary.as_str())
                };
                let curr_sum = if group_key.is_none() {
                    current_group_summaries
                        .as_ref()
                        .and_then(|m| m.get(group))
                        .map(String::as_str)
                } else {
                    current_summary
                };
                Self::from_summaries(prev_sum, curr_sum, Some(halves))
            };
            if let Some(c) = changes {
                result.insert(group.clone(), c);
            }
        }

        (!result.is_empty()).then_some(result)
    }

    /// Encodes group half-hours as JSON map `{ "GPV1.1": "001122..." }`.
    pub fn encode(halves: &BTreeMap<String, Vec<String>>) -> String {
        let mut encoded = BTreeMap::new();
        for (group, states) in halves {
            let compact: String = states
                .iter()
                .map(|s| match s.as_str() {
                    "yes" => '0',
                    "no" => '1',
                    "maybe" => '2',
                    _ => '3',
                })
                .collect();
            encoded.insert(group.as_str(), compact);
        }
        serde_json::to_string(&encoded).unwrap_or_else(|_| "{}".to_string())
    }

    /// Decodes a 48-character `'0'..'3'` compact string back into half-hour state names.
    pub fn decode(value: Option<&str>) -> Option<Vec<String>> {
        let s = value?;
        if s.len() != 48 || !s.bytes().all(|b| matches!(b, b'0'..=b'3')) {
            return None;
        }
        Some(
            s.bytes()
                .map(|b| match b {
                    b'0' => "yes",
                    b'1' => "no",
                    b'2' => "maybe",
                    _ => "unknown",
                })
                .map(str::to_string)
                .collect(),
        )
    }

    /// Compares two 48-element half-hour slices into a `ScheduleDayChanges` if any slot changed.
    pub fn compare(
        previous: &[String],
        current: &[String],
        actual_current: Option<&[String]>,
    ) -> Option<ScheduleDayChanges> {
        if previous.len() != 48 || current.len() != 48 {
            return None;
        }
        let mut changes = Vec::with_capacity(48);
        for half in 0..48 {
            let state = current[half].as_str();
            let c = if let Some(actual) = actual_current {
                if actual.get(half).map(String::as_str) != Some(state) {
                    ""
                } else {
                    Self::change_kind(state, Some(previous[half].as_str()))
                }
            } else {
                Self::change_kind(state, Some(previous[half].as_str()))
            };
            changes.push(c.to_string());
        }
        let result = ScheduleDayChanges {
            previous: previous.to_vec(),
            changes,
        };
        result.any().then_some(result)
    }

    /// Stable lowercase SHA-256 fingerprint for image cache keys; empty without changes.
    pub fn fingerprint(changes: Option<&BTreeMap<String, ScheduleDayChanges>>) -> String {
        let Some(map) = changes.filter(|m| !m.is_empty()) else {
            return String::new();
        };
        let mut text = String::new();
        for (group, day) in map {
            let _ = write!(
                text,
                "{group}={}|{};",
                day.previous.join(","),
                day.changes.join(",")
            );
        }
        hex::encode(Sha256::digest(text.as_bytes()))
    }
}

fn parse_half_hour_interval(interval: &str) -> Option<(i32, i32)> {
    let b = interval.as_bytes();
    if b.len() != 11
        || b[2] != b':'
        || b[5] != b'-'
        || b[8] != b':'
        || !b[0].is_ascii_digit()
        || !b[1].is_ascii_digit()
        || !b[6].is_ascii_digit()
        || !b[7].is_ascii_digit()
    {
        return None;
    }
    let m1 = &interval[3..5];
    let m2 = &interval[9..11];
    if !matches!(m1, "00" | "30") || !matches!(m2, "00" | "30") {
        return None;
    }
    let h1 = i32::from(b[0] - b'0') * 10 + i32::from(b[1] - b'0');
    let min1 = if m1 == "30" { 30 } else { 0 };
    let h2 = i32::from(b[6] - b'0') * 10 + i32::from(b[7] - b'0');
    let min2 = if m2 == "30" { 30 } else { 0 };
    Some((h1 * 60 + min1, h2 * 60 + min2))
}

fn read_group_values(json: &str) -> Option<HashMap<String, String>> {
    if json.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<HashMap<String, String>>(json).ok()
}

fn read_time_entries(preset: Option<&Value>) -> Vec<(String, i32)> {
    let Some(tz_obj) = preset
        .and_then(|p| p.get("time_zone"))
        .and_then(Value::as_object)
    else {
        return (0..24).map(|h| ((h + 1).to_string(), h * 60)).collect();
    };

    let mut entries = Vec::new();
    for (key, val) in tz_obj {
        let labels: Vec<&str> = val
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let raw = if labels.len() > 1 && !labels[1].trim().is_empty() {
            labels[1]
        } else {
            labels.first().copied().unwrap_or("")
        };
        if let Some(start) = parse_leading_hhmm(raw) {
            if (0..1440).contains(&start) {
                entries.push((key.clone(), start));
            }
        }
    }
    entries.sort_by_key(|(_, start)| *start);
    entries
}

fn parse_leading_hhmm(raw: &str) -> Option<i32> {
    let b = raw.as_bytes();
    let mut h_len = 0usize;
    while h_len < b.len() && h_len < 2 && b[h_len].is_ascii_digit() {
        h_len += 1;
    }
    if h_len == 0 {
        return None;
    }
    let h = raw[..h_len].parse::<i32>().ok()?;
    let m = if h_len + 3 <= b.len()
        && b[h_len] == b':'
        && matches!(b[h_len + 1], b'0'..=b'5')
        && b[h_len + 2].is_ascii_digit()
    {
        i32::from(b[h_len + 1] - b'0') * 10 + i32::from(b[h_len + 2] - b'0')
    } else {
        0
    };
    Some(h * 60 + m)
}

fn read_half_hour_states(schedule: &Value, entries: &[(String, i32)]) -> Vec<String> {
    let mut result = vec!["unknown".to_string(); 48];
    let half_hourly = entries.iter().any(|(_, start)| start % 60 == 30);

    let mut by_hour: BTreeMap<i32, Vec<&(String, i32)>> = BTreeMap::new();
    for entry in entries {
        by_hour.entry(entry.1 / 60).or_default().push(entry);
    }

    for (hour, group_entries) in by_hour {
        let hour_idx = hour as usize;
        if hour_idx >= 24 {
            continue;
        }
        let first = group_entries.iter().find(|(_, s)| s % 60 == 0);
        let second = group_entries.iter().find(|(_, s)| s % 60 == 30);
        let state = first
            .and_then(|(k, _)| schedule.get(k).and_then(Value::as_str))
            .map(normalize_slot_state)
            .unwrap_or("unknown");

        if half_hourly {
            result[hour_idx * 2] = merged_half_state(state).to_string();
            let second_state = second
                .and_then(|(k, _)| schedule.get(k).and_then(Value::as_str))
                .map(normalize_slot_state)
                .unwrap_or("unknown");
            result[hour_idx * 2 + 1] = merged_half_state(second_state).to_string();
        } else {
            let (a, b) = match state {
                "first" => ("no", "yes"),
                "second" => ("yes", "no"),
                "mfirst" => ("maybe", "yes"),
                "msecond" => ("yes", "maybe"),
                "nmfirst" => ("no", "maybe"),
                "nmsecond" => ("maybe", "no"),
                other => (other, other),
            };
            result[hour_idx * 2] = a.to_string();
            result[hour_idx * 2 + 1] = b.to_string();
        }
    }

    result
}

fn normalize_slot_state(state: &str) -> &'static str {
    match state.trim().to_ascii_lowercase().as_str() {
        "yes" => "yes",
        "no" => "no",
        "maybe" => "maybe",
        "first" => "first",
        "second" => "second",
        "mfirst" => "mfirst",
        "msecond" => "msecond",
        "nmfirst" => "nmfirst",
        "nmsecond" => "nmsecond",
        _ => "unknown",
    }
}

fn merged_half_state(state: &str) -> &'static str {
    match state {
        "first" | "second" | "nmfirst" | "nmsecond" => "no",
        "mfirst" | "msecond" => "maybe",
        "no" => "no",
        "yes" => "yes",
        "maybe" => "maybe",
        _ => "unknown",
    }
}

// ============================================================================
// PublishDeduplicationHelper (`PublishDeduplicationHelper.cs`)
// ============================================================================

pub struct PublishDeduplicationHelper;

impl PublishDeduplicationHelper {
    const SCHEDULE_OPERATION_KEY_PREFIX: &'static str = "schedule:";
    pub const DEFAULT_PENDING_OPERATION_TTL_SECS: i64 = 10 * 60;

    /// Builds an UPPERCASE SHA-256 hex operation key matching `PublishDeduplicationHelper.BuildOperationKey`.
    pub fn build_operation_key(
        subscription_id: &str,
        channel_chat_id: &str,
        day_key: &str,
        content_hash: &str,
    ) -> String {
        let payload = format!(
            "{}|{}|{}|{}",
            subscription_id.trim(),
            channel_chat_id.trim(),
            day_key.trim(),
            content_hash.trim()
        );
        hex::encode_upper(Sha256::digest(payload.as_bytes()))
    }

    /// Builds a `"schedule:<UPPERCASE_SHA256>"` operation key distinguishing actual schedule content.
    pub fn build_schedule_operation_key(
        subscription_id: &str,
        channel_chat_id: &str,
        day_key: &str,
        group_key: &str,
        schedule_hash: &str,
    ) -> String {
        format!(
            "{}{}",
            Self::SCHEDULE_OPERATION_KEY_PREFIX,
            Self::build_operation_key(
                subscription_id,
                channel_chat_id,
                day_key,
                &format!("{group_key}|{schedule_hash}")
            )
        )
    }

    /// Returns `true` when a matching in-flight pending send guard is still within TTL.
    pub fn should_skip_sending(
        message_state: Option<&DayMessageState>,
        operation_key: &str,
        now_utc: DateTime<Utc>,
        pending_operation_ttl: Duration,
    ) -> bool {
        let Some(state) = message_state else {
            return false;
        };
        let Some(pending_key) = state
            .pending_publish_operation_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            return false;
        };
        if operation_key.trim().is_empty() {
            return false;
        }
        let Some(registered_at) = state.pending_publish_registered_at_utc else {
            return false;
        };

        if pending_key.starts_with(Self::SCHEDULE_OPERATION_KEY_PREFIX)
            && pending_key != operation_key
        {
            return false;
        }

        let ttl = if pending_operation_ttl <= Duration::zero() {
            Duration::seconds(Self::DEFAULT_PENDING_OPERATION_TTL_SECS)
        } else {
            pending_operation_ttl
        };

        now_utc - registered_at < ttl
    }

    pub fn mark_pending_send(
        message_state: Option<DayMessageState>,
        day_epoch: i64,
        operation_key: String,
        now_utc: DateTime<Utc>,
    ) -> DayMessageState {
        let mut state = message_state.unwrap_or_default();
        state.day_epoch = day_epoch;
        state.pending_publish_operation_key = Some(operation_key);
        state.pending_publish_registered_at_utc = Some(now_utc);
        state.updated_at_utc = now_utc;
        state
    }

    pub fn clear_pending_send(message_state: &mut DayMessageState) {
        message_state.pending_publish_operation_key = None;
        message_state.pending_publish_registered_at_utc = None;
    }
}

// ============================================================================
// RegionalScheduleWatch (`RegionalScheduleWatch.cs`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegionalWatchObservationKind {
    Seeded,
    Unchanged,
    Changed,
    Reverted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionalScheduleSignature {
    pub day_hashes: BTreeMap<i64, String>,
    pub slots_key: String,
    pub fingerprint: String,
}

impl RegionalScheduleSignature {
    pub fn new(day_hashes: BTreeMap<i64, String>, slots_key: String) -> Self {
        let mut fp = slots_key.clone();
        for (epoch, hash) in &day_hashes {
            let _ = write!(fp, "|{epoch}:{hash}");
        }
        Self {
            day_hashes,
            slots_key,
            fingerprint: fp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionalWatchObservation {
    pub kind: RegionalWatchObservationKind,
    pub changed_epochs: Vec<i64>,
    pub slots_changed: bool,
    pub signature: RegionalScheduleSignature,
}

#[derive(Debug, Default)]
struct RegionalWatchKeyState {
    baseline: BTreeMap<i64, String>,
    slots_key: String,
    recently_seen: HashMap<(i64, String), DateTime<Utc>>,
}

/// Detects genuine regional schedule changes while suppressing flapping reverts within 15 minutes
/// (`RegionalScheduleWatch.cs`).
#[derive(Debug, Default)]
pub struct RegionalScheduleWatch {
    states: HashMap<String, RegionalWatchKeyState>,
}

impl RegionalScheduleWatch {
    pub const RECENTLY_SEEN_TTL_SECS: i64 = 15 * 60;

    pub fn new() -> Self {
        Self::default()
    }

    /// Computes a regional signature covering current/future days and slot layout (excluding timestamps).
    pub fn compute_signature(
        root: &Value,
        tz: Tz,
        now_utc: DateTime<Utc>,
    ) -> Option<RegionalScheduleSignature> {
        let data = root.get("fact")?.get("data")?.as_object()?;
        let today = now_utc.with_timezone(&tz).date_naive();
        let mut hashes = BTreeMap::new();

        for day_key in data.keys() {
            let Ok(epoch) = day_key.parse::<i64>() else {
                continue;
            };
            if epoch <= 0 {
                continue;
            }
            let Some(dt) = DateTime::<Utc>::from_timestamp(epoch, 0) else {
                continue;
            };
            if dt.with_timezone(&tz).date_naive() < today {
                continue;
            }
            hashes.insert(
                epoch,
                ScheduleCaptionBuilder::build_all_groups_schedule_signature(root, epoch),
            );
        }

        let slots_key = root
            .get("preset")
            .and_then(|p| p.get("time_zone"))
            .and_then(Value::as_object)
            .map(|slots| {
                let mut names: Vec<&String> = slots.keys().collect();
                names.sort_by(|a, b| {
                    let an = a.parse::<i32>().unwrap_or(i32::MAX);
                    let bn = b.parse::<i32>().unwrap_or(i32::MAX);
                    an.cmp(&bn).then_with(|| a.cmp(b))
                });
                names
                    .into_iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();

        Some(RegionalScheduleSignature::new(hashes, slots_key))
    }

    /// Records an observed signature for `key` and classifies it as `Seeded`, `Unchanged`, `Changed`, or `Reverted`.
    pub fn observe(
        &mut self,
        key: &str,
        signature: RegionalScheduleSignature,
        now_utc: DateTime<Utc>,
    ) -> RegionalWatchObservation {
        let Some(state) = self.states.get_mut(key) else {
            let mut state = RegionalWatchKeyState {
                baseline: signature.day_hashes.clone(),
                slots_key: signature.slots_key.clone(),
                recently_seen: HashMap::new(),
            };
            for (epoch, hash) in &signature.day_hashes {
                state.recently_seen.insert((*epoch, hash.clone()), now_utc);
            }
            self.states.insert(key.to_string(), state);
            return RegionalWatchObservation {
                kind: RegionalWatchObservationKind::Seeded,
                changed_epochs: Vec::new(),
                slots_changed: false,
                signature,
            };
        };

        let ttl = Duration::seconds(Self::RECENTLY_SEEN_TTL_SECS);
        state
            .recently_seen
            .retain(|_, seen_at| now_utc - *seen_at <= ttl);

        let changed_epochs: Vec<i64> = signature
            .day_hashes
            .iter()
            .filter(|(epoch, hash)| state.baseline.get(epoch) != Some(*hash))
            .map(|(&epoch, _)| epoch)
            .collect();
        let slots_changed = state.slots_key != signature.slots_key;

        let kind = if changed_epochs.is_empty() && !slots_changed {
            RegionalWatchObservationKind::Unchanged
        } else {
            let revert = !slots_changed
                && changed_epochs.iter().all(|epoch| {
                    signature
                        .day_hashes
                        .get(epoch)
                        .is_some_and(|h| state.recently_seen.contains_key(&(*epoch, h.clone())))
                });
            let k = if revert {
                RegionalWatchObservationKind::Reverted
            } else {
                RegionalWatchObservationKind::Changed
            };
            for (epoch, hash) in &state.baseline {
                state.recently_seen.insert((*epoch, hash.clone()), now_utc);
            }
            for &epoch in &changed_epochs {
                if let Some(hash) = signature.day_hashes.get(&epoch) {
                    state.baseline.insert(epoch, hash.clone());
                }
            }
            state.slots_key = signature.slots_key.clone();
            k
        };

        for (epoch, hash) in &signature.day_hashes {
            state.recently_seen.insert((*epoch, hash.clone()), now_utc);
        }
        if let Some(&oldest_current) = signature.day_hashes.keys().next() {
            state.baseline.retain(|&epoch, _| epoch >= oldest_current);
        }

        RegionalWatchObservation {
            kind,
            changed_epochs,
            slots_changed,
            signature,
        }
    }

    pub fn forget(&mut self, key: &str) {
        self.states.remove(key);
    }
}

// ============================================================================
// ScheduleReminderPlanner (`ScheduleReminderPlanner.cs`)
// ============================================================================

pub struct ScheduleReminderPlanner;

impl ScheduleReminderPlanner {
    pub const MAXIMUM_LATENESS_SECS: i64 = 90;

    /// Plans upcoming definite outage reminders for a Data API house subscription.
    pub fn for_house(
        publication: &ChannelSubscriptionState,
        house: &DtekDataApiSubscription,
        tz: Tz,
        now_utc: DateTime<Utc>,
    ) -> Vec<ScheduleReminderOccurrence> {
        if !eligible(publication)
            || publication.line_selection_needs_confirmation
            || !house.enabled
            || !house.monitoring_active
            || house.is_stale
            || house.data_status.as_ref().map(|s| s.status.as_str()) != Some("current")
            || !recent_timestamp(house.last_checked_at.as_deref(), now_utc)
        {
            return Vec::new();
        }
        let Some(expected_source) = source_id_for_region(&publication.region_id) else {
            return Vec::new();
        };
        if (
            expected_source,
            settlement(publication),
            publication.street.as_str(),
            publication.house.as_str(),
        ) != (
            house.source_id.as_str(),
            house.settlement.as_str(),
            house.street.as_str(),
            house.building.as_str(),
        ) {
            return Vec::new();
        }

        let Some(state) = house.state.as_ref().filter(|v| v.is_object()) else {
            return Vec::new();
        };
        if !json_bool(state, "address_available") || !json_bool(state, "schedule_applicable") {
            return Vec::new();
        }
        let Some(address) = state.get("address") else {
            return Vec::new();
        };
        if (
            json_str(address, "source_id"),
            json_str(address, "settlement"),
            json_str(address, "street"),
            json_str(address, "building"),
        ) != (
            Some(house.source_id.as_str()),
            Some(house.settlement.as_str()),
            Some(house.street.as_str()),
            Some(house.building.as_str()),
        ) {
            return Vec::new();
        }
        if state
            .get("schedule_status")
            .and_then(|s| json_str(s, "availability"))
            != Some("available")
        {
            return Vec::new();
        }
        let Some(lines) = state.get("lines").and_then(Value::as_array) else {
            return Vec::new();
        };

        let group = effective_group(publication);
        let candidates: Vec<&Value> = lines
            .iter()
            .filter(|line| {
                json_str(line, "group") == Some(group.as_str())
                    && (publication.selected_line_id.trim().is_empty()
                        || json_str(line, "id") == Some(publication.selected_line_id.as_str()))
            })
            .collect();
        if candidates.len() != 1 {
            return Vec::new();
        }
        let Some(schedule) = candidates[0].get("schedule").filter(|v| v.is_object()) else {
            return Vec::new();
        };
        if json_bool(schedule, "context_only") {
            return Vec::new();
        }
        let Some(days_obj) = schedule.get("days").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(slots) = schedule.get("time_zone") else {
            return Vec::new();
        };

        let days: Vec<(&str, Option<&Value>)> = days_obj
            .iter()
            .map(|(epoch, day_val)| (epoch.as_str(), day_val.get("hours")))
            .collect();
        plan_reminders(publication, &group, slots, &days, tz, now_utc)
    }

    /// Plans upcoming definite outage reminders for a regional group schedule.
    pub fn for_group(
        publication: &ChannelSubscriptionState,
        region: &DtekDataApiRegionSchedule,
        tz: Tz,
        now_utc: DateTime<Utc>,
    ) -> Vec<ScheduleReminderOccurrence> {
        if !eligible(publication)
            || region.is_stale
            || !recent_timestamp(region.last_checked_at.as_deref(), now_utc)
            || source_id_for_region(&publication.region_id) != Some(region.source_id.as_str())
        {
            return Vec::new();
        }
        let Some(days_obj) = region.fact.get("data").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(slots) = region.preset.get("time_zone") else {
            return Vec::new();
        };
        let group = effective_group(publication);
        let days: Vec<(&str, Option<&Value>)> = days_obj
            .iter()
            .map(|(epoch, day_val)| (epoch.as_str(), day_val.get(&group)))
            .collect();
        plan_reminders(publication, &group, slots, &days, tz, now_utc)
    }
}

fn plan_reminders(
    publication: &ChannelSubscriptionState,
    group: &str,
    slot_definitions: &Value,
    days: &[(&str, Option<&Value>)],
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Vec<ScheduleReminderOccurrence> {
    let valid = if publication.region_id == "chernivtsi" {
        crate::regions::is_whole_queue(group)
    } else {
        is_valid_gpv_group(group)
    };
    if !valid {
        return Vec::new();
    }
    let Some(slots_obj) = slot_definitions.as_object() else {
        return Vec::new();
    };

    let mut definitions: Vec<(&str, i32, i32)> = Vec::with_capacity(slots_obj.len());
    for (key, val) in slots_obj {
        let Some(arr) = val.as_array() else {
            return Vec::new();
        };
        if arr.len() < 3 {
            return Vec::new();
        }
        let (Some(start), Some(end)) = (parse_slot_minute(&arr[1]), parse_slot_minute(&arr[2]))
        else {
            return Vec::new();
        };
        // Suppliers can label the end of the final hour as either 00:00 or 24:00.
        let end = if start == 23 * 60 && end == 0 {
            24 * 60
        } else {
            end
        };
        if end - start != 60 {
            return Vec::new();
        }
        definitions.push((key.as_str(), start, end));
    }
    definitions.sort_by_key(|(_, start, _)| *start);
    if definitions.len() != 24
        || definitions[0].1 != 0
        || definitions[23].2 != 1440
        || definitions.windows(2).any(|w| w[0].2 != w[1].1)
    {
        return Vec::new();
    }

    let local_today = now_utc.with_timezone(&tz).date_naive();
    let Some(yesterday) = local_today.pred_opt() else {
        return Vec::new();
    };
    let Some(tomorrow) = local_today.succ_opt() else {
        return Vec::new();
    };

    let mut segments: Vec<(NaiveDateTime, NaiveDateTime, &'static str)> = Vec::new();
    for &(epoch_str, hours_opt) in days {
        let Ok(seconds) = epoch_str.parse::<i64>() else {
            continue;
        };
        let Some(hours) = hours_opt.filter(|v| v.is_object()) else {
            continue;
        };
        let Some(day_dt) = DateTime::<Utc>::from_timestamp(seconds, 0) else {
            continue;
        };
        let day_local = day_dt.with_timezone(&tz);
        if day_local.time() != NaiveTime::MIN {
            continue;
        }
        let day_date = day_local.date_naive();
        if day_date < yesterday || day_date > tomorrow {
            continue;
        }
        let Some(midnight) = day_date.and_hms_opt(0, 0, 0) else {
            continue;
        };

        let mut expanded = Vec::with_capacity(48);
        let mut valid_day = true;
        for &(slot_key, start_min, _) in &definitions {
            let Some(val) = json_str(hours, slot_key) else {
                valid_day = false;
                break;
            };
            let (first, second) = match val.trim().to_ascii_lowercase().as_str() {
                "yes" => ("yes", "yes"),
                "no" => ("no", "no"),
                "first" => ("no", "yes"),
                "second" => ("yes", "no"),
                "maybe" => ("maybe", "maybe"),
                "mfirst" => ("maybe", "yes"),
                "msecond" => ("yes", "maybe"),
                "nmfirst" => ("no", "maybe"),
                "nmsecond" => ("maybe", "no"),
                _ => {
                    valid_day = false;
                    break;
                }
            };
            let start = midnight + Duration::minutes(i64::from(start_min));
            expanded.push((start, start + Duration::minutes(30), first));
            expanded.push((
                start + Duration::minutes(30),
                start + Duration::minutes(60),
                second,
            ));
        }
        if valid_day {
            segments.extend(expanded);
        }
    }

    segments.sort_by_key(|(start, _, _)| *start);
    if segments.windows(2).any(|w| w[0].0 == w[1].0) {
        return Vec::new();
    }

    let max_lateness = Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);
    let mut result = Vec::new();
    let mut i = 1usize;
    while i < segments.len() {
        if segments[i].2 != "no" || segments[i - 1].2 != "yes" || segments[i - 1].1 != segments[i].0
        {
            i += 1;
            continue;
        }
        let mut end_idx = i;
        while end_idx + 1 < segments.len()
            && segments[end_idx + 1].2 == "no"
            && segments[end_idx].1 == segments[end_idx + 1].0
        {
            end_idx += 1;
        }
        let start_utc = local_to_utc_lenient(segments[i].0, tz);
        let end_utc = local_to_utc_lenient(segments[end_idx].1, tz);
        if end_utc > start_utc {
            let occurrence = ScheduleReminderOccurrence {
                group: group.to_string(),
                start_utc,
                end_utc,
                minutes: publication.reminder_minutes,
            };
            let due = occurrence.due_at_utc();
            if occurrence.start_utc > now_utc
                && due >= now_utc - max_lateness
                && publication
                    .reminder_configured_at_utc
                    .is_none_or(|cfg_at| due >= cfg_at)
            {
                result.push(occurrence);
            }
        }
        i = end_idx + 1;
    }
    result
}

fn eligible(publication: &ChannelSubscriptionState) -> bool {
    publication.enabled
        && !publication.is_all_groups_subscription
        && matches!(publication.reminder_minutes, 15 | 30)
        && supports_address_collection(Some(&publication.region_id))
}

fn effective_group(publication: &ChannelSubscriptionState) -> String {
    let raw = publication
        .manual_group_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(publication.group_key.as_deref())
        .unwrap_or("");
    raw.trim().to_ascii_uppercase()
}

fn settlement(publication: &ChannelSubscriptionState) -> &str {
    if source_id_for_region(&publication.region_id) == Some("dtek-kyiv") {
        ""
    } else {
        publication.city.as_str()
    }
}

fn recent_timestamp(text: Option<&str>, now_utc: DateTime<Utc>) -> bool {
    let Some(raw) = text else {
        return false;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(raw.trim()) else {
        return false;
    };
    let utc = parsed.with_timezone(&Utc);
    utc <= now_utc + Duration::minutes(1) && utc >= now_utc - Duration::minutes(10)
}

/// Both bot pickers use the same active directory. The daily rows are the
/// authority, even if every slot in a row is "yes". Presets can span several
/// dates and retain names from a previous numbering scheme.
#[must_use]
pub fn active_group_keys(source_id: &str, fact: &Value, preset: &Value) -> Vec<String> {
    let valid = |key: &str| {
        if source_id == "eos-chernivtsi" {
            crate::regions::is_whole_queue(key)
        } else {
            is_valid_gpv_group(key)
        }
    };
    let mut groups = Vec::new();
    if let Some(days) = fact.get("data").and_then(Value::as_object) {
        for day in days.values().filter_map(Value::as_object) {
            for (key, hours) in day {
                if valid(key) && hours.as_object().is_some_and(|h| !h.is_empty()) {
                    groups.push(key.clone());
                }
            }
        }
    }
    if groups.is_empty() && !crate::regions::needs_published_groups(source_id) {
        if let Some(names) = preset.get("sch_names").and_then(Value::as_object) {
            groups.extend(names.keys().filter(|key| valid(key)).cloned());
        }
    }
    groups.sort_unstable_by(|a, b| crate::comparers::compare_outage_groups(a, b));
    groups.dedup();
    groups
}

fn is_valid_gpv_group(group: &str) -> bool {
    let Some(rest) = group.strip_prefix("GPV") else {
        return false;
    };
    let Some((major, minor)) = rest.split_once('.') else {
        return false;
    };
    is_positive_digits(major) && is_positive_digits(minor)
}

fn is_positive_digits(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && matches!(b[0], b'1'..=b'9') && b[1..].iter().all(u8::is_ascii_digit)
}

fn json_str<'a>(val: &'a Value, field: &str) -> Option<&'a str> {
    val.as_object()?.get(field)?.as_str()
}

fn json_bool(val: &Value, field: &str) -> bool {
    val.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_bool)
        == Some(true)
}

fn parse_slot_minute(val: &Value) -> Option<i32> {
    let text = val.as_str()?;
    if text == "24:00" {
        return Some(1440);
    }
    let b = text.as_bytes();
    if b.len() != 5
        || b[2] != b':'
        || !b[0].is_ascii_digit()
        || !b[1].is_ascii_digit()
        || !b[3].is_ascii_digit()
        || !b[4].is_ascii_digit()
    {
        return None;
    }
    let h = i32::from(b[0] - b'0') * 10 + i32::from(b[1] - b'0');
    let m = i32::from(b[3] - b'0') * 10 + i32::from(b[4] - b'0');
    if h < 24 && m < 60 {
        Some(h * 60 + m)
    } else {
        None
    }
}
