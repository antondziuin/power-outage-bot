use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::models::{ChannelSubscriptionState, HourState, PostAppearanceSettings};
use crate::time::{format_dd_mm_yyyy, local_day_epoch, local_to_utc_lenient, ukrainian_weekday};

/// Subscription label helper (`Shared/SubscriptionDisplayLabel.cs`).
pub struct SubscriptionDisplayLabel;

impl SubscriptionDisplayLabel {
    /// Remove only the exact generated group suffix when another field shows it.
    /// Callers keep the original subscription label for standalone notices and hashes.
    #[must_use]
    pub fn without_repeated_group<'a>(
        address: &'a str,
        group: &str,
        is_group_only: bool,
        appearance: Option<&PostAppearanceSettings>,
    ) -> &'a str {
        if !is_group_only
            || !group.starts_with("Група ")
            || appearance
                .and_then(|s| s.custom_address_text.as_deref())
                .is_some_and(|alias| !alias.trim().is_empty())
        {
            return address;
        }
        if address == group {
            return "";
        }
        address
            .strip_suffix(group)
            .and_then(|prefix| prefix.strip_suffix(", "))
            .unwrap_or(address)
    }

    /// Strips the legacy trailing `"(без адреси)"` suffix (case-insensitive) if present.
    pub fn without_legacy_address_suffix(label: Option<&str>) -> String {
        const SUFFIX: &str = "(без адреси)";
        let raw = label.unwrap_or("");
        let trimmed = raw.trim_end();
        let trimmed_lower = trimmed.to_lowercase();
        if trimmed_lower.ends_with(SUFFIX) {
            let suffix_chars = SUFFIX.chars().count();
            let total_chars = trimmed.chars().count();
            let prefix: String = trimmed.chars().take(total_chars - suffix_chars).collect();
            prefix.trim_end().to_string()
        } else {
            raw.to_string()
        }
    }
}

// ============================================================================
// ScheduleNotificationTimeHelper (`ScheduleNotificationTimeHelper.cs`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleChangeTimeSnapshot {
    pub day_epoch: i64,
    pub current_schedule_slots_summary: Option<String>,
}

pub struct ScheduleNotificationTimeHelper;

impl ScheduleNotificationTimeHelper {
    /// Extracts up to `limit` distinct future outage start labels sorted chronologically.
    pub fn build_nearest_outage_candidates(
        schedule_changes: &[ScheduleChangeTimeSnapshot],
        now_utc: DateTime<Utc>,
        tz: Tz,
        limit: usize,
    ) -> Vec<String> {
        let mut starts = extract_future_outage_starts(schedule_changes, now_utc, tz);
        starts.sort();
        let now_local = now_utc.with_timezone(&tz);
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        let take_limit = limit.max(1);
        for start in starts {
            let label = format_outage_label(start.with_timezone(&tz), now_local, false);
            let key = label.to_lowercase();
            if seen.insert(key) {
                result.push(label);
                if result.len() >= take_limit {
                    break;
                }
            }
        }
        result
    }

    /// Returns the earliest upcoming outage start instant across `schedule_changes`.
    pub fn resolve_nearest_outage_start(
        schedule_changes: &[ScheduleChangeTimeSnapshot],
        now_utc: DateTime<Utc>,
        tz: Tz,
    ) -> Option<DateTime<Utc>> {
        extract_future_outage_starts(schedule_changes, now_utc, tz)
            .into_iter()
            .min()
    }

    /// Formats the remaining (future/active) portion of a schedule summary relative to `now_utc`.
    pub fn format_relevant_schedule_summary(
        schedule_summary: Option<&str>,
        day_epoch: i64,
        now_utc: DateTime<Utc>,
        tz: Tz,
    ) -> String {
        let Some(summary) = schedule_summary.filter(|s| !s.trim().is_empty()) else {
            return "невідомо".to_string();
        };

        let Some(day_dt) = DateTime::<Utc>::from_timestamp(day_epoch, 0) else {
            return summary.trim().to_string();
        };
        let day_local = day_dt.with_timezone(&tz).date_naive();

        let mut parts = Vec::new();
        let mut found_intervals = false;

        for section in summary.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if matches!(section, PARTIAL_SUMMARY | REFERENCE_SUMMARY) {
                parts.push(section.to_string());
                continue;
            }
            let matches = find_interval_matches(section);
            let Some(first_match) = matches.first() else {
                continue;
            };
            found_intervals = true;

            let raw_cat = section[..first_match.byte_start]
                .trim()
                .trim_end_matches(':')
                .trim();
            let category = if raw_cat.is_empty() {
                "відключення"
            } else {
                raw_cat
            };

            let mut intervals: Vec<(DateTime<Utc>, DateTime<Utc>)> =
                parse_intervals_from_matches(&matches, day_local, tz)
                    .into_iter()
                    .filter(|(_, end)| *end > now_utc)
                    .map(|(start, end)| (if start < now_utc { now_utc } else { start }, end))
                    .collect();
            intervals.sort_by_key(|(start, _)| *start);

            let mut merged: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
            for (start, end) in intervals {
                if let Some(last) = merged.last_mut() {
                    if start <= last.1 {
                        if end > last.1 {
                            last.1 = end;
                        }
                        continue;
                    }
                }
                merged.push((start, end));
            }

            if !merged.is_empty() {
                let formatted: Vec<String> = merged
                    .into_iter()
                    .map(|(s, e)| {
                        let sl = s.with_timezone(&tz);
                        let el = e.with_timezone(&tz);
                        format!(
                            "{:02}:{:02}-{:02}:{:02}",
                            sl.hour(),
                            sl.minute(),
                            el.hour(),
                            el.minute()
                        )
                    })
                    .collect();
                parts.push(format!("{category}: {}", formatted.join(", ")));
            }
        }

        if !found_intervals {
            return summary.trim().to_string();
        }
        if parts.is_empty() {
            "відключень за графіком не очікується".to_string()
        } else {
            parts.join("; ")
        }
    }

    /// End of a verified scheduled outage at this instant, never an estimate of physical restoration.
    #[must_use]
    pub fn active_outage_end(
        summary: &str,
        day_epoch: i64,
        now_utc: DateTime<Utc>,
        tz: Tz,
    ) -> Option<DateTime<Utc>> {
        let date = DateTime::<Utc>::from_timestamp(day_epoch, 0)?
            .with_timezone(&tz)
            .date_naive();
        let mut active_end = None;
        for (start, end) in mandatory_ranges(summary)? {
            let from = schedule_boundary(date, start, tz)?;
            let until = schedule_boundary(date, end, tz)?;
            if from <= now_utc && now_utc < until {
                active_end = Some(until);
            }
        }
        active_end
    }

    /// Compare original boundaries before the notification renderer clips active intervals to now.
    #[must_use]
    pub fn describe_interval_shift(
        previous: &str,
        current: &str,
        day_epoch: i64,
        now_utc: DateTime<Utc>,
        tz: Tz,
    ) -> Option<String> {
        let old = mandatory_ranges(previous)?;
        let new = mandatory_ranges(current)?;
        let (&[(a, b)], &[(c, d)]) = (old.as_slice(), new.as_slice()) else {
            return None;
        };
        let (label, before, after) = match (a == c, b == d) {
            (false, true) => ("Початок", a, c),
            (true, false) => ("Завершення", b, d),
            _ => return None,
        };
        let date = DateTime::<Utc>::from_timestamp(day_epoch, 0)?
            .with_timezone(&tz)
            .date_naive();
        let from = schedule_boundary(date, before, tz)?;
        let to = schedule_boundary(date, after, tz)?;
        let delta = (to - from).num_minutes();
        if from.max(to) <= now_utc || delta != i64::from(after - before) {
            return None;
        }
        let direction = if after < before {
            "раніше"
        } else {
            "пізніше"
        };
        let duration = ScheduleCaptionBuilder::format_duration_minutes((after - before).abs());
        Some(format!(
            "{label} на {duration} {direction} — о {} замість {}",
            format_time(after),
            format_time(before)
        ))
    }

    /// Returns `true` when the relevant (non-past) portion of the schedule summary changed.
    pub fn has_meaningful_change(
        previous: Option<&str>,
        current: Option<&str>,
        day_epoch: i64,
        now_utc: DateTime<Utc>,
        tz: Tz,
    ) -> bool {
        let (Some(prev), Some(curr)) = (
            previous.filter(|s| !s.trim().is_empty()),
            current.filter(|s| !s.trim().is_empty()),
        ) else {
            return true;
        };
        Self::format_relevant_schedule_summary(Some(prev), day_epoch, now_utc, tz)
            != Self::format_relevant_schedule_summary(Some(curr), day_epoch, now_utc, tz)
    }
}

// Only canonical, fully verified summaries qualify. Never strip trust warnings
// or infer the type of a bare time range from a legacy notification.
fn mandatory_ranges(summary: &str) -> Option<Vec<(i32, i32)>> {
    let ranges = summary.trim().strip_prefix("відключення:")?;
    let mut result = Vec::new();
    let mut last_end = 0;
    for range in ranges.split(',') {
        let (start, end) = range.trim().split_once('-')?;
        if !is_hhmm(start.as_bytes()) || !is_hhmm(end.as_bytes()) {
            return None;
        }
        let start = parse_clock_minutes(start)?;
        let end = parse_clock_minutes(end)?;
        if start < last_end || start >= end {
            return None;
        }
        result.push((start, end));
        last_end = end;
    }
    Some(result)
}

fn schedule_boundary(date: NaiveDate, minutes: i32, tz: Tz) -> Option<DateTime<Utc>> {
    date.and_time(NaiveTime::MIN)
        .checked_add_signed(Duration::minutes(i64::from(minutes)))?
        .and_local_timezone(tz)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

struct IntervalMatch<'a> {
    byte_start: usize,
    start_str: &'a str,
    end_str: &'a str,
}

/// Scans `section` for `HH:MM\s*-\s*HH:MM` matches without regex overhead.
fn find_interval_matches(section: &str) -> Vec<IntervalMatch<'_>> {
    let bytes = section.as_bytes();
    let mut matches = Vec::new();
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        if is_hhmm(&bytes[i..i + 5]) {
            let start_str = &section[i..i + 5];
            let mut j = i + 5;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'-' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j + 5 <= bytes.len() && is_hhmm(&bytes[j..j + 5]) {
                    let end_str = &section[j..j + 5];
                    matches.push(IntervalMatch {
                        byte_start: i,
                        start_str,
                        end_str,
                    });
                    i = j + 5;
                    continue;
                }
            }
        }
        i += 1;
    }
    matches
}

fn is_hhmm(slice: &[u8]) -> bool {
    slice.len() == 5
        && slice[0].is_ascii_digit()
        && slice[1].is_ascii_digit()
        && slice[2] == b':'
        && slice[3].is_ascii_digit()
        && slice[4].is_ascii_digit()
}

fn parse_hhmm_strict(s: &str) -> Option<(u32, u32)> {
    let b = s.as_bytes();
    if !is_hhmm(b) {
        return None;
    }
    let h = u32::from(b[0] - b'0') * 10 + u32::from(b[1] - b'0');
    let m = u32::from(b[3] - b'0') * 10 + u32::from(b[4] - b'0');
    if h < 24 && m < 60 {
        Some((h, m))
    } else {
        None
    }
}

fn parse_schedule_time_with_24(s: &str) -> Option<(NaiveTime, i64)> {
    if s == "24:00" {
        return Some((NaiveTime::from_hms_opt(0, 0, 0)?, 1));
    }
    let (h, m) = parse_hhmm_strict(s)?;
    Some((NaiveTime::from_hms_opt(h, m, 0)?, 0))
}

fn extract_future_outage_starts(
    changes: &[ScheduleChangeTimeSnapshot],
    now_utc: DateTime<Utc>,
    tz: Tz,
) -> Vec<DateTime<Utc>> {
    let mut result = Vec::new();
    for change in changes {
        let Some(summary) = change
            .current_schedule_slots_summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let Some(day_dt) = DateTime::<Utc>::from_timestamp(change.day_epoch, 0) else {
            continue;
        };
        let day_local = day_dt.with_timezone(&tz).date_naive();
        for m in find_interval_matches(summary) {
            if let Some((h, min)) = parse_hhmm_strict(m.start_str) {
                if let Some(time) = NaiveTime::from_hms_opt(h, min, 0) {
                    let start_utc = local_to_utc_lenient(day_local.and_time(time), tz);
                    if start_utc >= now_utc {
                        result.push(start_utc);
                    }
                }
            }
        }
    }
    result
}

fn parse_intervals_from_matches(
    matches: &[IntervalMatch<'_>],
    day_local: NaiveDate,
    tz: Tz,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut intervals = Vec::new();
    for m in matches {
        let Some((start_time, start_shift)) = parse_schedule_time_with_24(m.start_str) else {
            continue;
        };
        let Some((end_time, end_shift)) = parse_schedule_time_with_24(m.end_str) else {
            continue;
        };
        let Some(start_date) = day_local.checked_add_signed(Duration::days(start_shift)) else {
            continue;
        };
        let Some(mut end_date) = day_local.checked_add_signed(Duration::days(end_shift)) else {
            continue;
        };
        let start_naive = start_date.and_time(start_time);
        let mut end_naive = end_date.and_time(end_time);
        if end_naive <= start_naive {
            let Some(next_day) = end_date.checked_add_signed(Duration::days(1)) else {
                continue;
            };
            end_date = next_day;
            end_naive = end_date.and_time(end_time);
        }
        let start_utc = local_to_utc_lenient(start_naive, tz);
        let end_utc = local_to_utc_lenient(end_naive, tz);
        intervals.push((start_utc, end_utc));
    }
    intervals
}

fn format_outage_label(
    outage_start_local: DateTime<Tz>,
    now_local: DateTime<Tz>,
    with_preposition: bool,
) -> String {
    let start_date = outage_start_local.date_naive();
    let today = now_local.date_naive();
    let hm = format!(
        "{:02}:{:02}",
        outage_start_local.hour(),
        outage_start_local.minute()
    );
    if start_date == today {
        return if with_preposition {
            format!("сьогодні о {hm}")
        } else {
            format!("сьогодні {hm}")
        };
    }
    if today.succ_opt() == Some(start_date) {
        return if with_preposition {
            format!("завтра о {hm}")
        } else {
            format!("завтра {hm}")
        };
    }
    let dm = format!("{:02}.{:02}", start_date.day(), start_date.month());
    if with_preposition {
        format!("{dm} о {hm}")
    } else {
        format!("{dm} {hm}")
    }
}

// ============================================================================
// ScheduleCaptionBuilder (`ScheduleCaptionBuilder.cs`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayCaptionBuildResult {
    pub caption: String,
    pub group_label: String,
    pub content_signature: String,
    pub legacy_content_signature: String,
    pub schedule_signature: String,
    pub legacy_schedule_signature: String,
    pub schedule_slots_summary: String,
    pub has_scheduled_outages: bool,
    pub has_schedule_data: bool,
    /// Every expected supplier interval is present and has a recognized status.
    pub has_complete_schedule: bool,
    /// The group is a fallback and has not been reconfirmed for this address.
    pub reference_only: bool,
    pub caption_meta_signature: String,
}

const PARTIAL_SUMMARY: &str = "неповний графік";
const REFERENCE_SUMMARY: &str = "довідковий графік, чергу не підтверджено";

impl DayCaptionBuildResult {
    /// Return only interval information for trust-only transition detection.
    #[must_use]
    pub fn strip_status(summary: &str) -> &str {
        let mut value = summary.trim();
        for prefix in [PARTIAL_SUMMARY, REFERENCE_SUMMARY] {
            if let Some(rest) = value.strip_prefix(prefix) {
                value = rest.trim_start_matches(';').trim_start();
            }
        }
        if value == "відключень за графіком не очікується" {
            ""
        } else {
            value
        }
    }

    #[must_use]
    pub fn confirms_no_outages(&self) -> bool {
        self.has_complete_schedule && !self.reference_only && !self.has_scheduled_outages
    }
}

#[derive(Debug, Clone)]
struct TimeZoneSlot {
    slot_key: String,
    start_minutes: i32,
    end_minutes: i32,
}

pub struct ScheduleCaptionBuilder;

impl ScheduleCaptionBuilder {
    /// Backwards compatibility with stored subscriptions predating the explicit snapshot flag.
    pub const REFERENCE_GROUP_SUFFIX: &'static str = " (довідковий графік)";

    /// Builds 48 half-hour cell characters (`'0'`=yes, `'1'`=no, `'2'`=maybe, `'3'`=unknown)
    /// using the schedule JSON's supplier slot boundaries.
    pub fn build_half_hour_cells(root: &Value, group_key: &str, day_epoch: i64) -> String {
        let mut cells = ['3'; 48];
        let Some(day) = try_get_day_schedule(root, day_epoch, group_key) else {
            return cells.iter().collect();
        };
        for slot in resolve_time_zone_slots(root.get("preset")) {
            let value = try_read_string(day, &slot.slot_key).map(|s| s.trim().to_ascii_lowercase());
            for (index, cell) in cells.iter_mut().enumerate() {
                let minute = (index as i32) * 30;
                if minute < slot.start_minutes || minute >= slot.end_minutes {
                    continue;
                }
                let first = minute < (slot.start_minutes + 30).min(slot.end_minutes);
                *cell = match value.as_deref() {
                    Some("yes") => '0',
                    Some("no") => '1',
                    Some("maybe") => '2',
                    Some("first") => {
                        if first {
                            '1'
                        } else {
                            '0'
                        }
                    }
                    Some("second") => {
                        if first {
                            '0'
                        } else {
                            '1'
                        }
                    }
                    Some("mfirst") => {
                        if first {
                            '2'
                        } else {
                            '0'
                        }
                    }
                    Some("msecond") => {
                        if first {
                            '0'
                        } else {
                            '2'
                        }
                    }
                    Some("nmfirst") => {
                        if first {
                            '1'
                        } else {
                            '2'
                        }
                    }
                    Some("nmsecond") => {
                        if first {
                            '2'
                        } else {
                            '1'
                        }
                    }
                    _ => '3',
                };
            }
        }
        cells.iter().collect()
    }

    /// Builds caption and all signatures for a single-group day schedule (`ScheduleCaptionBuilder.Build`).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors C# ScheduleCaptionBuilder.Build signature for 1:1 call-site parity"
    )]
    pub fn build(
        schedule_root: &Value,
        group_key: &str,
        day_epoch: i64,
        publish_day_label: Option<&str>,
        address_label: &str,
        fallback_group_label: Option<&str>,
        outage_info: Option<&str>,
        tz: Tz,
        appearance: Option<&PostAppearanceSettings>,
    ) -> DayCaptionBuildResult {
        Self::build_for_publication(
            schedule_root,
            group_key,
            day_epoch,
            publish_day_label,
            address_label,
            fallback_group_label,
            outage_info,
            tz,
            appearance,
            false,
        )
    }

    /// The generated group-only label can be shortened in the visible caption.
    /// Keep the original label in both hashes to avoid editing old posts on upgrade.
    #[expect(
        clippy::too_many_arguments,
        reason = "same inputs as build plus group-only context"
    )]
    pub fn build_for_publication(
        schedule_root: &Value,
        group_key: &str,
        day_epoch: i64,
        publish_day_label: Option<&str>,
        address_label: &str,
        fallback_group_label: Option<&str>,
        outage_info: Option<&str>,
        tz: Tz,
        appearance: Option<&PostAppearanceSettings>,
        is_group_only: bool,
    ) -> DayCaptionBuildResult {
        let reference_only = schedule_root.get("referenceOnly").and_then(Value::as_bool)
            == Some(true)
            || fallback_group_label
                .is_some_and(|label| label.trim_end().ends_with(Self::REFERENCE_GROUP_SUFFIX));
        let group_label = resolve_group_label(
            schedule_root,
            group_key,
            fallback_group_label.map(|label| {
                label
                    .trim_end()
                    .trim_end_matches(Self::REFERENCE_GROUP_SUFFIX)
            }),
        );
        let day_schedule = try_get_day_schedule(schedule_root, day_epoch, group_key);
        let has_day_schedule = day_schedule.is_some();
        let time_zone_slots = resolve_time_zone_slots(schedule_root.get("preset"));
        let fact_update = schedule_root
            .get("fact")
            .and_then(|f| try_read_string(f, "update"));
        let normalized_address_label = address_label.trim();
        let normalized_group_label = group_label.trim();

        let mut mandatory_chunks: Vec<(i32, i32)> = Vec::new();
        let mut probable_chunks: Vec<(i32, i32)> = Vec::new();

        let mut content_sig = String::new();
        let _ = write!(
            content_sig,
            "{day_epoch}|{group_key}|hasDaySchedule:{}|",
            if has_day_schedule { '1' } else { '0' }
        );
        let mut schedule_sig = String::new();
        let _ = write!(
            schedule_sig,
            "{day_epoch}|hasDaySchedule:{}|",
            if has_day_schedule { '1' } else { '0' }
        );
        let mut legacy_schedule_sig = format!("{day_epoch}|");
        let mut has_any_slot_data = false;

        for slot in &time_zone_slots {
            let raw_state = day_schedule.and_then(|d| try_read_string(d, &slot.slot_key));
            if raw_state.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                has_any_slot_data = true;
            }
            let state = raw_state
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".to_string());

            let _ = write!(content_sig, "{}:{};", slot.slot_key, state);
            let _ = write!(schedule_sig, "{}:{};", slot.slot_key, state);
            let _ = write!(legacy_schedule_sig, "{}:{};", slot.slot_key, state);

            match state.as_str() {
                "no" => mandatory_chunks.push((slot.start_minutes, slot.end_minutes)),
                "first" => mandatory_chunks.push((
                    slot.start_minutes,
                    (slot.start_minutes + 30).min(slot.end_minutes),
                )),
                "second" => mandatory_chunks.push((
                    (slot.start_minutes + 30).min(slot.end_minutes),
                    slot.end_minutes,
                )),
                "maybe" => probable_chunks.push((slot.start_minutes, slot.end_minutes)),
                "mfirst" => probable_chunks.push((
                    slot.start_minutes,
                    (slot.start_minutes + 30).min(slot.end_minutes),
                )),
                "msecond" => probable_chunks.push((
                    (slot.start_minutes + 30).min(slot.end_minutes),
                    slot.end_minutes,
                )),
                "nmfirst" => {
                    let mid = (slot.start_minutes + 30).min(slot.end_minutes);
                    mandatory_chunks.push((slot.start_minutes, mid));
                    probable_chunks.push((mid, slot.end_minutes));
                }
                "nmsecond" => {
                    let mid = (slot.start_minutes + 30).min(slot.end_minutes);
                    probable_chunks.push((slot.start_minutes, mid));
                    mandatory_chunks.push((mid, slot.end_minutes));
                }
                _ => {}
            }
        }

        let trimmed_outage_info = outage_info
            .filter(|_| !reference_only)
            .map(str::trim)
            .unwrap_or("");
        let trimmed_fact_update = fact_update.as_deref().map(str::trim).unwrap_or("");
        let merged_mandatory = merge_chunks(&mandatory_chunks);
        let merged_probable = merge_chunks(&probable_chunks);
        let has_schedule_data = has_day_schedule && has_any_slot_data;
        let has_complete_schedule = day_schedule.is_some_and(|day| {
            has_complete_coverage(schedule_root.get("preset"), day, &time_zone_slots)
        });

        let default_appearance = PostAppearanceSettings::default();
        let s = appearance.unwrap_or(&default_appearance);
        let date_emoji = s.date_prefix.as_deref().unwrap_or("📅");
        let address_emoji = s.address_prefix.as_deref().unwrap_or("🏠");
        let group_emoji = s.group_prefix.as_deref().unwrap_or("🔌");
        let outage_emoji = s.outage_prefix.as_deref().unwrap_or("🔴");
        let possible_emoji = s.possible_prefix.as_deref().unwrap_or("🟠");
        let info_emoji = s.info_prefix.as_deref().unwrap_or("ℹ️");
        let update_time_emoji = s.update_time_prefix.as_deref().unwrap_or("🕒");
        let no_outage_emoji = s.no_outage_prefix.as_deref().unwrap_or("✅");
        let no_data_emoji = s.no_data_prefix.as_deref().unwrap_or("⚠️");
        let total_outage_emoji = s.total_outage_prefix.as_deref().unwrap_or("⏱");

        let day_in_zone = DateTime::<Utc>::from_timestamp(day_epoch, 0)
            .unwrap_or_default()
            .with_timezone(&tz);
        let date_label = format_dd_mm_yyyy(day_in_zone.date_naive());
        let weekday_label = ukrainian_weekday(day_in_zone.weekday());
        let date_with_weekday = if s.show_weekday {
            format!("{date_label} ({weekday_label})")
        } else {
            date_label
        };
        let normalized_publish_day_label = publish_day_label.map(str::trim).unwrap_or("");
        let date_line = if normalized_publish_day_label.is_empty() {
            format!("{date_emoji} {date_with_weekday}")
        } else {
            format!("{date_emoji} {normalized_publish_day_label}: {date_with_weekday}")
        };
        let effective_address_label = s
            .custom_address_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(normalized_address_label);

        let mut header_section = Vec::new();
        let mut meta_section = Vec::new();
        let mut schedule_section = Vec::new();
        let mut details_section = Vec::new();
        let mut footer_section = Vec::new();

        // Always precede customizable fields so hiding a label or reaching Telegram's
        // length limit cannot drop the qualification.
        if reference_only && schedule_root["referenceReason"] != "queued_pending" {
            let group = group_key.strip_prefix("GPV").unwrap_or(group_key);
            let warning = match schedule_root["referenceReason"].as_str() {
                Some("queued") => format!(
                    "⚠️ Адреса ще в черзі на перевірку. Показуємо графік останньої підтвердженої групи {group}."
                ),
                Some("missing_group") => format!(
                    "⚠️ Оператор не вказав групу для цієї адреси. Показуємо орієнтовний графік групи {group}."
                ),
                Some("unavailable") => format!(
                    "⚠️ Не вдалося оновити дані адреси. Показуємо орієнтовний графік групи {group}."
                ),
                _ => format!("ℹ️ Орієнтовний графік групи {group}."),
            };
            header_section.push(warning);
        }
        if has_schedule_data && !has_complete_schedule {
            header_section.push("⚠️ Графік неповний. Частина годин невідома.".to_string());
        }
        let warning = header_section.join("\n");
        if !warning.is_empty() {
            let _ = write!(content_sig, "|{warning}");
        }

        if let Some(h) = s
            .header_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            header_section.push(h.to_string());
        }
        if s.show_date_line {
            meta_section.push(date_line);
        }
        if s.show_address_line {
            let address = SubscriptionDisplayLabel::without_repeated_group(
                effective_address_label,
                normalized_group_label,
                is_group_only && s.show_group_line,
                appearance,
            );
            if !address.is_empty() {
                meta_section.push(format!("{address_emoji} {address}"));
            }
        }
        if s.show_group_line {
            meta_section.push(format!("{group_emoji} {normalized_group_label}"));
        }

        let has_scheduled_outages =
            has_schedule_data && (!merged_mandatory.is_empty() || !merged_probable.is_empty());
        let mut summary = Vec::new();
        if has_schedule_data && !has_complete_schedule {
            summary.push(PARTIAL_SUMMARY.to_string());
        }
        if reference_only {
            summary.push(REFERENCE_SUMMARY.to_string());
        }
        if summary.is_empty() || has_scheduled_outages || !has_schedule_data {
            summary.push(build_schedule_slots_summary(
                has_schedule_data,
                &merged_mandatory,
                &merged_probable,
            ));
        }
        let schedule_slots_summary = summary.join("; ");

        if !has_schedule_data {
            schedule_section.push(format!(
                "{no_data_emoji} Дані графіка для цієї доби недоступні"
            ));
        } else if !has_scheduled_outages && has_complete_schedule && !reference_only {
            schedule_section.push(format!(
                "{no_outage_emoji} Відключень за графіком не очікується"
            ));
        } else if s.show_outage_times_lines {
            if !merged_mandatory.is_empty() {
                schedule_section.push(format_interval_block(
                    outage_emoji,
                    "Відключення",
                    &merged_mandatory,
                    s.show_outage_duration,
                    s.multiline_intervals,
                ));
            }
            if !merged_probable.is_empty() {
                schedule_section.push(format_interval_block(
                    possible_emoji,
                    "Можливі",
                    &merged_probable,
                    s.show_outage_duration,
                    s.multiline_intervals,
                ));
            }
            if s.show_total_outage_hours {
                let total_line = format_total_outage_hours_line(
                    total_outage_emoji,
                    &merged_mandatory,
                    &merged_probable,
                );
                if !total_line.is_empty() {
                    schedule_section.push(total_line);
                }
            }
        }

        if s.show_outage_info_line && !trimmed_outage_info.is_empty() {
            details_section.push(format!("{info_emoji} {trimmed_outage_info}"));
        }
        if s.show_update_time_line && !trimmed_fact_update.is_empty() {
            details_section.push(format!(
                "{update_time_emoji} Оновлено: {trimmed_fact_update}"
            ));
        }
        if let Some(f) = s
            .footer_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            footer_section.push(f.to_string());
        }

        let raw_caption = join_sections(
            &[
                header_section,
                meta_section,
                schedule_section,
                details_section,
                footer_section,
            ],
            s.blank_line_between_sections,
        );

        let appearance_hash = Self::build_appearance_hash(s);
        let signature = sha256_lower_hex(&format!(
            "{content_sig}|{normalized_address_label}|{trimmed_outage_info}|{trimmed_fact_update}|{appearance_hash}"
        ));
        let legacy_content_signature = sha256_lower_hex(&format!(
            "{content_sig}|{normalized_address_label}|{normalized_group_label}|{trimmed_outage_info}|{trimmed_fact_update}"
        ));
        let schedule_signature = sha256_lower_hex(&schedule_sig);
        let legacy_schedule_signature = sha256_lower_hex(&legacy_schedule_sig);
        let caption = Self::escape_telegram_caption(&raw_caption);

        let caption_meta_parts = [
            "caption-meta-v1".to_string(),
            s.header_text
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            if s.show_date_line {
                format!("{date_emoji} {date_with_weekday}")
            } else {
                String::new()
            },
            if s.show_address_line {
                format!("{address_emoji} {effective_address_label}")
            } else {
                String::new()
            },
            if s.show_group_line {
                format!("{group_emoji} {normalized_group_label}")
            } else {
                String::new()
            },
            s.footer_text
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            if s.blank_line_between_sections {
                "1".to_string()
            } else {
                "0".to_string()
            },
            appearance_hash,
        ];
        let mut caption_meta = caption_meta_parts.join("\u{001f}");
        if !has_schedule_data {
            caption_meta.push_str("\u{001f}missing");
        }
        if !warning.is_empty() {
            let _ = write!(caption_meta, "\u{001f}{warning}");
        }
        let caption_meta_signature = sha256_lower_hex(&caption_meta);

        DayCaptionBuildResult {
            caption,
            group_label,
            content_signature: signature,
            legacy_content_signature,
            schedule_signature,
            legacy_schedule_signature,
            schedule_slots_summary,
            has_scheduled_outages,
            has_schedule_data,
            has_complete_schedule,
            reference_only,
            caption_meta_signature,
        }
    }

    /// Builds caption and signatures for an all-groups regional schedule (`ScheduleCaptionBuilder.BuildAllGroups`).
    pub fn build_all_groups(
        schedule_root: &Value,
        day_epoch: i64,
        publish_day_label: Option<&str>,
        region_label: &str,
        tz: Tz,
        appearance: Option<&PostAppearanceSettings>,
    ) -> DayCaptionBuildResult {
        let has_outages = Self::any_group_has_outages_for_day(schedule_root, day_epoch);
        let has_day_data = has_any_day_data(schedule_root, day_epoch);
        let has_complete_schedule = has_day_data && all_groups_complete(schedule_root, day_epoch);
        let fact_update = schedule_root
            .get("fact")
            .and_then(|f| try_read_string(f, "update"));
        let trimmed_fact_update = fact_update.as_deref().map(str::trim).unwrap_or("");

        let default_appearance = PostAppearanceSettings::default();
        let s = appearance.unwrap_or(&default_appearance);
        let date_emoji = s.date_prefix.as_deref().unwrap_or("📅");
        let update_time_emoji = s.update_time_prefix.as_deref().unwrap_or("🕒");
        let no_outage_emoji = s.no_outage_prefix.as_deref().unwrap_or("✅");
        let no_data_emoji = s.no_data_prefix.as_deref().unwrap_or("⚠️");

        let day_in_zone = DateTime::<Utc>::from_timestamp(day_epoch, 0)
            .unwrap_or_default()
            .with_timezone(&tz);
        let date_label = format_dd_mm_yyyy(day_in_zone.date_naive());
        let weekday_label = ukrainian_weekday(day_in_zone.weekday());
        let date_with_weekday = if s.show_weekday {
            format!("{date_label} ({weekday_label})")
        } else {
            date_label
        };
        let normalized_publish_day_label = publish_day_label.map(str::trim).unwrap_or("");
        let date_line = if normalized_publish_day_label.is_empty() {
            format!("{date_emoji} {date_with_weekday}")
        } else {
            format!("{date_emoji} {normalized_publish_day_label}: {date_with_weekday}")
        };

        let effective_region_label = if let Some(custom) = s
            .custom_address_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            custom.to_string()
        } else if !region_label.trim().is_empty() {
            format!("{}, всі групи", region_label.trim())
        } else {
            String::new()
        };

        let mut header_section = Vec::new();
        let mut meta_section = Vec::new();
        let mut schedule_section = Vec::new();
        let mut details_section = Vec::new();
        let mut footer_section = Vec::new();

        if has_day_data && !has_complete_schedule {
            header_section
                .push("⚠️ Не вдалося прочитати всі години в опублікованому графіку.".to_string());
        }
        if let Some(h) = s
            .header_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            header_section.push(h.to_string());
        }
        if s.show_date_line {
            meta_section.push(date_line);
        }
        if s.show_address_line && !effective_region_label.is_empty() {
            let address_icon = s.address_prefix.as_deref().unwrap_or("📊");
            meta_section.push(format!("{address_icon} {effective_region_label}"));
        }
        if !has_day_data {
            schedule_section.push(format!(
                "{no_data_emoji} Дані графіка для цієї доби недоступні"
            ));
        } else if !has_outages && has_complete_schedule {
            schedule_section.push(format!(
                "{no_outage_emoji} В опублікованих групах відключень не очікується"
            ));
        }
        if s.show_update_time_line && !trimmed_fact_update.is_empty() {
            details_section.push(format!(
                "{update_time_emoji} Оновлено: {trimmed_fact_update}"
            ));
        }
        if let Some(f) = s
            .footer_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            footer_section.push(f.to_string());
        }

        let raw_caption = join_sections(
            &[
                header_section,
                meta_section,
                schedule_section,
                details_section,
                footer_section,
            ],
            s.blank_line_between_sections,
        );

        let mut content_sig_prefix = format!(
            "allgroups|{day_epoch}|hasDayData:{}|hasOutages:{}",
            if has_day_data { '1' } else { '0' },
            if has_outages { '1' } else { '0' }
        );
        if has_day_data && !has_complete_schedule {
            content_sig_prefix.push_str("|partial");
        }
        let schedule_signature =
            Self::build_all_groups_schedule_signature(schedule_root, day_epoch);
        let appearance_hash = Self::build_appearance_hash(s);
        let signature = sha256_lower_hex(&format!(
            "{content_sig_prefix}|{region_label}|{trimmed_fact_update}|{appearance_hash}"
        ));
        let caption_meta_signature = sha256_lower_hex(&format!(
            "{content_sig_prefix}|{region_label}|{appearance_hash}"
        ));
        let schedule_slots_summary = if has_day_data {
            if !has_complete_schedule {
                "неповний графік"
            } else if has_outages {
                "є відключення"
            } else {
                "відключень за графіком не очікується"
            }
        } else {
            "дані графіка недоступні"
        }
        .to_string();

        DayCaptionBuildResult {
            caption: Self::escape_telegram_caption(&raw_caption),
            group_label: if s.selected_group_keys.is_empty() {
                "Всі групи"
            } else {
                "Вибрані групи"
            }
            .to_string(),
            content_signature: signature.clone(),
            legacy_content_signature: signature,
            schedule_signature: schedule_signature.clone(),
            legacy_schedule_signature: schedule_signature,
            schedule_slots_summary,
            has_scheduled_outages: has_outages,
            has_schedule_data: has_day_data,
            has_complete_schedule,
            reference_only: false,
            caption_meta_signature,
        }
    }

    /// Add actual group intervals when the image is unavailable. The incoming header
    /// is already escaped Telegram HTML. Keep each row whole, including its entities.
    pub fn all_groups_text_fallback(
        schedule_root: &Value,
        day_epoch: i64,
        caption: &str,
    ) -> String {
        const LIMIT: usize = 4096;
        const MORE: &str = "\n⚠️ Показано лише частину груп.";
        let mut text = if caption.encode_utf16().count() + MORE.encode_utf16().count() <= LIMIT {
            caption.trim().to_string()
        } else {
            "Графік за групами".to_string()
        };
        let Some(day) = schedule_root
            .get("fact")
            .and_then(|fact| fact.get("data"))
            .and_then(|data| data.get(day_epoch.to_string()))
            .and_then(Value::as_object)
        else {
            return text;
        };
        let mut groups = day.keys().collect::<Vec<_>>();
        groups.sort_unstable_by(|a, b| crate::comparers::compare_outage_groups(a, b));
        for key in groups {
            let built = Self::build(
                schedule_root,
                key,
                day_epoch,
                None,
                "",
                None,
                None,
                crate::time::KYIV_TZ,
                None,
            );
            let label = if built.group_label.chars().count() > 100 {
                key.chars().take(100).collect()
            } else {
                built.group_label
            };
            let row = format!("{label} — {}", built.schedule_slots_summary);
            let row = Self::escape_telegram_caption(&row);
            if text.encode_utf16().count()
                + row.encode_utf16().count()
                + MORE.encode_utf16().count()
                + 1
                > LIMIT
            {
                text.push_str(MORE);
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&row);
        }
        text
    }

    /// Truncates `caption` to Telegram's 1024 UTF-16 code-unit limit without splitting surrogate
    /// pairs, then HTML-escapes `&`, `<`, and `>` (`ScheduleCaptionBuilder.EscapeTelegramCaption`).
    pub fn escape_telegram_caption(caption: &str) -> String {
        let mut utf16_len = 0usize;
        let mut cut_byte = caption.len();
        for (byte_idx, ch) in caption.char_indices() {
            let unit_len = ch.len_utf16();
            if utf16_len + unit_len > 1024 {
                cut_byte = byte_idx;
                break;
            }
            utf16_len += unit_len;
        }
        let truncated = &caption[..cut_byte];
        let mut out = String::with_capacity(truncated.len());
        for ch in truncated.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
        }
        out
    }

    /// Returns `true` if any group has at least one mandatory or probable outage slot on `day_epoch`.
    pub fn any_group_has_outages_for_day(schedule_root: &Value, day_epoch: i64) -> bool {
        let day_key = day_epoch.to_string();
        let Some(day_node) = schedule_root
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(|d| d.get(&day_key))
            .and_then(Value::as_object)
        else {
            return false;
        };

        let slots = resolve_time_zone_slots(schedule_root.get("preset"));
        for group_node in day_node.values() {
            if !group_node.is_object() {
                continue;
            }
            for slot in &slots {
                let Some(raw) = try_read_string(group_node, &slot.slot_key) else {
                    continue;
                };
                if raw.trim().is_empty() {
                    continue;
                }
                if matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "no" | "first" | "second" | "maybe" | "mfirst" | "msecond" | "nmfirst" | "nmsecond"
                ) {
                    return true;
                }
            }
        }
        false
    }

    /// Computes a stable lowercase SHA-256 signature over every group's slot states on `day_epoch`.
    pub fn build_all_groups_schedule_signature(schedule_root: &Value, day_epoch: i64) -> String {
        let mut sb = format!("allgroups|{day_epoch}|");
        let day_key = day_epoch.to_string();
        let Some(day_node) = schedule_root
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(|d| d.get(&day_key))
            .and_then(Value::as_object)
        else {
            sb.push_str("nodata");
            return sha256_lower_hex(&sb);
        };

        let slots = resolve_time_zone_slots(schedule_root.get("preset"));
        if !all_groups_complete(schedule_root, day_epoch) {
            sb.push_str("partial|");
        }
        let mut groups: Vec<(&String, &Value)> = day_node.iter().collect();
        groups.sort_by_key(|(a, _)| *a);

        for (group_name, group_val) in groups {
            sb.push_str(group_name);
            sb.push(':');
            if !group_val.is_object() {
                sb.push_str("?;");
                continue;
            }
            for slot in &slots {
                let state = try_read_string(group_val, &slot.slot_key)
                    .map(|s| s.trim().to_ascii_lowercase());
                sb.push_str(state.as_deref().unwrap_or("u"));
                sb.push(',');
            }
            sb.push(';');
        }

        sha256_lower_hex(&sb)
    }

    /// Formats duration in Ukrainian (`"2 год 30 хв"`, `"4 год"`, `"30 хв"`).
    pub fn format_duration_minutes(total_minutes: i32) -> String {
        let clamped = total_minutes.max(0);
        let hours = clamped / 60;
        let minutes = clamped % 60;
        if hours > 0 && minutes > 0 {
            format!("{hours} год {minutes} хв")
        } else if hours > 0 {
            format!("{hours} год")
        } else {
            format!("{minutes} хв")
        }
    }

    /// Exact port of `ScheduleCaptionBuilder.BuildAppearanceHash`.
    pub fn build_appearance_hash(s: &PostAppearanceSettings) -> String {
        let mut sb = String::new();
        sb.push(if s.show_date_line { '1' } else { '0' });
        sb.push(if s.show_address_line { '1' } else { '0' });
        sb.push(if s.show_group_line { '1' } else { '0' });
        sb.push(if s.show_outage_times_lines { '1' } else { '0' });
        sb.push(if s.show_outage_info_line { '1' } else { '0' });
        sb.push(if s.show_update_time_line { '1' } else { '0' });
        for field in [
            &s.date_prefix,
            &s.address_prefix,
            &s.group_prefix,
            &s.outage_prefix,
            &s.possible_prefix,
            &s.info_prefix,
            &s.update_time_prefix,
            &s.no_outage_prefix,
            &s.no_data_prefix,
            &s.header_text,
            &s.footer_text,
        ] {
            sb.push('|');
            if let Some(val) = field.as_deref() {
                sb.push_str(val);
            }
        }

        if !s.show_weekday
            || s.show_outage_duration
            || s.show_total_outage_hours
            || s.multiline_intervals
            || s.blank_line_between_sections
            || s.total_outage_prefix
                .as_deref()
                .is_some_and(|v| !v.is_empty())
            || s.custom_address_text
                .as_deref()
                .is_some_and(|v| !v.is_empty())
        {
            sb.push('|');
            sb.push(if s.show_weekday { '1' } else { '0' });
            sb.push(if s.show_outage_duration { '1' } else { '0' });
            sb.push(if s.show_total_outage_hours { '1' } else { '0' });
            sb.push(if s.multiline_intervals { '1' } else { '0' });
            sb.push(if s.blank_line_between_sections {
                '1'
            } else {
                '0'
            });
            sb.push('|');
            if let Some(val) = s.total_outage_prefix.as_deref() {
                sb.push_str(val);
            }
            sb.push('|');
            if let Some(val) = s.custom_address_text.as_deref() {
                sb.push_str(val);
            }
        }

        sb
    }

    /// Builds a sample preview caption for post appearance configuration (`ScheduleCaptionBuilder.BuildSamplePreview`).
    pub fn build_sample_preview(
        subscription: &ChannelSubscriptionState,
        tz: Tz,
        now_utc: DateTime<Utc>,
    ) -> String {
        let now_local = now_utc.with_timezone(&tz);
        let day_epoch = local_day_epoch(now_local.date_naive(), tz);
        let updated_str = format!(
            "{} {:02}:{:02}",
            format_dd_mm_yyyy(now_local.date_naive()),
            now_local.hour(),
            now_local.minute()
        );

        let mut group_slots: BTreeMap<_, _> =
            (1..=24).map(|hour| (hour.to_string(), "yes")).collect();
        if subscription.is_all_groups_subscription {
            group_slots.insert("9".into(), "no");
            group_slots.insert("10".into(), "no");
            let doc = serde_json::json!({
                "fact": {
                    "today": day_epoch,
                    "update": updated_str,
                    "data": {
                        day_epoch.to_string(): {
                            "GPV1.1": group_slots
                        }
                    }
                }
            });
            return Self::build_all_groups(
                &doc,
                day_epoch,
                Some("На сьогодні"),
                &subscription.address_label,
                tz,
                subscription.post_appearance_settings.as_ref(),
            )
            .caption;
        }

        let group_key = subscription
            .group_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("GPV1.1");
        for (k, v) in [
            ("9", "no"),
            ("10", "no"),
            ("11", "no"),
            ("12", "no"),
            ("15", "maybe"),
            ("16", "maybe"),
            ("19", "no"),
            ("20", "no"),
            ("21", "no"),
            ("22", "no"),
        ] {
            group_slots.insert(k.into(), v);
        }
        let doc = serde_json::json!({
            "fact": {
                "today": day_epoch,
                "update": updated_str,
                "data": {
                    day_epoch.to_string(): {
                        group_key: group_slots
                    }
                }
            }
        });
        let addr = if subscription.address_label.trim().is_empty() {
            "вул. Прикладна, 1"
        } else {
            &subscription.address_label
        };
        let fallback_group = subscription.group_label.as_deref().unwrap_or(group_key);
        Self::build_for_publication(
            &doc,
            group_key,
            day_epoch,
            Some("На сьогодні"),
            addr,
            Some(fallback_group),
            Some("Планові роботи до 14:00"),
            tz,
            subscription.post_appearance_settings.as_ref(),
            subscription.is_group_only(),
        )
        .caption
    }
}

/// Supplier windows describe the local clock face, including on DST transitions.
/// Check the entire day and each boundary, not just the number of map entries.
fn has_complete_coverage(preset: Option<&Value>, day: &Value, slots: &[TimeZoneSlot]) -> bool {
    let Some(hours) = day.as_object() else {
        return false;
    };
    if hours.len() != slots.len()
        || preset
            .and_then(|p| p.get("time_zone"))
            .is_some_and(|zones| zones.as_object().is_none_or(|map| map.len() != slots.len()))
    {
        return false;
    }
    let mut cursor = 0;
    for slot in slots {
        if slot.start_minutes != cursor {
            return false;
        }
        let Some(token) = hours.get(&slot.slot_key).and_then(Value::as_str) else {
            return false;
        };
        let minutes = slot.end_minutes - slot.start_minutes;
        match HourState::from_token(token) {
            HourState::Unknown => return false,
            HourState::Yes | HourState::No | HourState::Maybe if minutes == 30 => {}
            _ if minutes == 60 => {}
            _ => return false,
        }
        cursor = slot.end_minutes;
    }
    cursor == 24 * 60
}

fn all_groups_complete(root: &Value, day_epoch: i64) -> bool {
    let Some(groups) = root
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(|data| data.get(day_epoch.to_string()))
        .and_then(Value::as_object)
    else {
        return false;
    };
    has_complete_group_rows(groups, root.get("preset"))
}

/// Validate every published row using the supplier's slot boundaries. Preset
/// labels can include retired queues and are not the roster for this date.
#[must_use]
pub fn has_complete_group_rows(
    groups: &serde_json::Map<String, Value>,
    preset: Option<&Value>,
) -> bool {
    let slots = resolve_time_zone_slots(preset);
    !groups.is_empty()
        && groups
            .values()
            .all(|day| has_complete_coverage(preset, day, &slots))
}

fn has_any_day_data(schedule_root: &Value, day_epoch: i64) -> bool {
    let day_key = day_epoch.to_string();
    let Some(day_node) = schedule_root
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(|d| d.get(&day_key))
        .and_then(Value::as_object)
    else {
        return false;
    };
    day_node.values().any(Value::is_object)
}

fn try_get_day_schedule<'a>(root: &'a Value, day_epoch: i64, group_key: &str) -> Option<&'a Value> {
    let day_key = day_epoch.to_string();
    let group_node = root
        .get("fact")?
        .get("data")?
        .get(&day_key)?
        .get(group_key)?;
    group_node.is_object().then_some(group_node)
}

fn resolve_time_zone_slots(preset: Option<&Value>) -> Vec<TimeZoneSlot> {
    let Some(tz_node) = preset
        .and_then(|p| p.get("time_zone"))
        .and_then(Value::as_object)
    else {
        return (0..24)
            .map(|hour| TimeZoneSlot {
                slot_key: (hour + 1).to_string(),
                start_minutes: hour * 60,
                end_minutes: (hour + 1) * 60,
            })
            .collect();
    };

    // Never extend an interval up to the next start: doing so fills missing
    // hours with the previous state, including an unwarranted "yes".
    let mut slots = tz_node
        .iter()
        .filter_map(|(key, node)| {
            let arr = node.as_array()?;
            let label = arr.first()?.as_str().unwrap_or_default();
            let range = label.split_once('-');
            let start = match arr.get(1) {
                Some(value) => parse_clock_minutes(value.as_str()?)?,
                None => parse_clock_minutes(range.map_or(label, |(from, _)| from))?,
            };
            let mut end = match arr.get(2) {
                Some(value) => parse_clock_minutes(value.as_str()?)?,
                None => match range {
                    Some((_, to)) => parse_clock_minutes(to)?,
                    None => start + if tz_node.len() == 48 { 30 } else { 60 },
                },
            };
            if end == 0 && start > 0 {
                end = 24 * 60;
            }
            (start < end && end <= 24 * 60).then(|| TimeZoneSlot {
                slot_key: key.clone(),
                start_minutes: start,
                end_minutes: end,
            })
        })
        .collect::<Vec<_>>();
    slots.sort_by_key(|slot| slot.start_minutes);
    slots
}

fn parse_clock_minutes(value: &str) -> Option<i32> {
    let value = value.trim();
    let (h, m) = value.split_once(':').unwrap_or((value, "00"));
    if !(1..=2).contains(&h.len())
        || m.len() != 2
        || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (h, m) = (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?);
    ((h < 24 && m < 60) || (h == 24 && m == 0)).then_some(h * 60 + m)
}

fn merge_chunks(chunks: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut ordered: Vec<(i32, i32)> = chunks.iter().copied().filter(|(s, e)| e > s).collect();
    if ordered.is_empty() {
        return Vec::new();
    }
    ordered.sort_by_key(|(s, _)| *s);

    let mut merged = vec![ordered[0]];
    for &(start, end) in &ordered[1..] {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn format_time(minutes: i32) -> String {
    let clamped = minutes.clamp(0, 24 * 60);
    format!("{:02}:{:02}", clamped / 60, clamped % 60)
}

fn format_single_interval(start: i32, end: i32, show_duration: bool, spaced_dash: bool) -> String {
    let sep = if spaced_dash { " - " } else { "-" };
    let range = format!("{}{sep}{}", format_time(start), format_time(end));
    if !show_duration || end <= start {
        range
    } else {
        format!(
            "{range} ({})",
            ScheduleCaptionBuilder::format_duration_minutes(end - start)
        )
    }
}

fn format_intervals(intervals: &[(i32, i32)], show_duration: bool) -> String {
    intervals
        .iter()
        .map(|&(s, e)| format_single_interval(s, e, show_duration, false))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_interval_block(
    prefix: &str,
    label: &str,
    intervals: &[(i32, i32)],
    show_duration: bool,
    multiline: bool,
) -> String {
    if !multiline {
        return format!(
            "{prefix} {label}: {}",
            format_intervals(intervals, show_duration)
        );
    }
    let mut sb = format!("{prefix} {label}:");
    for &(start, end) in intervals {
        sb.push('\n');
        sb.push_str("• ");
        sb.push_str(&format_single_interval(start, end, show_duration, true));
    }
    sb
}

fn format_total_outage_hours_line(
    prefix: &str,
    mandatory: &[(i32, i32)],
    probable: &[(i32, i32)],
) -> String {
    let m_mins: i32 = mandatory.iter().map(|&(s, e)| (e - s).max(0)).sum();
    let p_mins: i32 = probable.iter().map(|&(s, e)| (e - s).max(0)).sum();
    if m_mins > 0 && p_mins > 0 {
        format!(
            "{prefix} Всього без світла: {} (+{} можливі)",
            ScheduleCaptionBuilder::format_duration_minutes(m_mins),
            ScheduleCaptionBuilder::format_duration_minutes(p_mins)
        )
    } else if m_mins > 0 {
        format!(
            "{prefix} Всього без світла: {}",
            ScheduleCaptionBuilder::format_duration_minutes(m_mins)
        )
    } else if p_mins > 0 {
        format!(
            "{prefix} Можливі відключення: {}",
            ScheduleCaptionBuilder::format_duration_minutes(p_mins)
        )
    } else {
        String::new()
    }
}

fn build_schedule_slots_summary(
    has_schedule_data: bool,
    mandatory: &[(i32, i32)],
    probable: &[(i32, i32)],
) -> String {
    if !has_schedule_data {
        return "дані графіка недоступні".to_string();
    }
    let mut parts = Vec::new();
    if !mandatory.is_empty() {
        parts.push(format!(
            "відключення: {}",
            format_intervals(mandatory, false)
        ));
    }
    if !probable.is_empty() {
        parts.push(format!("можливі: {}", format_intervals(probable, false)));
    }
    if parts.is_empty() {
        "відключень за графіком не очікується".to_string()
    } else {
        parts.join("; ")
    }
}

fn join_sections(sections: &[Vec<String>], blank_line_between_sections: bool) -> String {
    let non_empty: Vec<String> = sections
        .iter()
        .filter(|sec| !sec.is_empty())
        .map(|sec| sec.join("\n"))
        .collect();
    if non_empty.is_empty() {
        return String::new();
    }
    let sep = if blank_line_between_sections {
        "\n\n"
    } else {
        "\n"
    };
    non_empty.join(sep)
}

fn resolve_group_label(root: &Value, group_key: &str, fallback: Option<&str>) -> String {
    if let Some(label) = root
        .get("preset")
        .and_then(|p| p.get("sch_names"))
        .and_then(|n| n.get(group_key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return normalize_group_label_for_ui(label);
    }
    if let Some(fb) = fallback.map(str::trim).filter(|s| !s.is_empty()) {
        return normalize_group_label_for_ui(fb);
    }
    normalize_group_label_for_ui(group_key)
}

fn normalize_group_label_for_ui(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let upper = trimmed.to_uppercase();
    let rest = upper
        .strip_prefix("GPV")
        .or_else(|| upper.strip_prefix("ГРУПА"))
        .or_else(|| upper.strip_prefix("ЧЕРГА"))
        .map(str::trim_start)
        .unwrap_or(upper.as_str());

    if let Some((major, minor)) = rest.split_once('.') {
        if !major.is_empty()
            && !minor.is_empty()
            && major.bytes().all(|b| b.is_ascii_digit())
            && minor.bytes().all(|b| b.is_ascii_digit())
        {
            return format!("Група {major}.{minor}");
        }
    }
    trimmed.to_string()
}

fn try_read_string(node: &Value, property_name: &str) -> Option<String> {
    let prop = node.as_object()?.get(property_name)?;
    match prop {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(true) => Some("true".to_string()),
        Value::Bool(false) => Some("false".to_string()),
        _ => None,
    }
}

fn sha256_lower_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}
