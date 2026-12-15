use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub use dtek_core::schedule::ScheduleDayChanges;
use regex::Regex;
use sha2::{Digest, Sha256};

const UNAVAILABLE_SUMMARY: &str = "дані графіка недоступні";
const NO_OUTAGES_SUMMARY: &str = "відключень за графіком не очікується";

const CHANGE_KINDS: &[(&str, &str)] = &[
    ("added", "+ Нове відключення"),
    ("removed", "− Скасоване відключення"),
    ("changed", "↔ Змінено тип відключення"),
];

/// The change of one half-hour against the previous schedule: `added`, `removed`,
/// `changed` (`no` and `maybe` swapped), or empty string.
#[must_use]
pub fn change_kind_between(now: &str, was: Option<&str>) -> &'static str {
    let Some(was) = was else {
        return "";
    };
    if now == "unknown" || was == "unknown" || now == was {
        return "";
    }
    let outage = matches!(now, "no" | "maybe");
    let was_outage = matches!(was, "no" | "maybe");
    if outage == was_outage {
        "changed"
    } else if outage {
        "added"
    } else {
        "removed"
    }
}

/// The change of a cell spanning `[start_minutes, start_minutes + minutes)` from 48 half-hour changes.
#[must_use]
pub fn cell_change(changes: Option<&[String]>, start_minutes: i32, minutes: i32) -> &'static str {
    let Some(changes) = changes else {
        return "";
    };
    if start_minutes < 0 || minutes <= 0 {
        return "";
    }
    let start_half = (start_minutes / 30) as usize;
    let end_half = ((start_minutes + minutes + 29) / 30).min(48) as usize;
    let mut found: Option<&'static str> = None;
    for half in start_half..end_half {
        let Some(raw) = changes.get(half).map(String::as_str) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let kind = match raw {
            "added" => "added",
            "removed" => "removed",
            "changed" => "changed",
            _ => continue,
        };
        match found {
            None => found = Some(kind),
            Some(prev) if prev == kind => {}
            Some(_) => return "changed",
        }
    }
    found.unwrap_or("")
}

/// The change CSS classes of a cell spanning `[start_minutes, start_minutes + minutes)`.
#[must_use]
pub fn cell_change_classes(
    changes: Option<&[String]>,
    start_minutes: i32,
    minutes: i32,
    mut kinds: Option<&mut BTreeSet<String>>,
) -> String {
    let Some(changes) = changes else {
        return String::new();
    };
    if start_minutes >= 0 && start_minutes % 30 == 0 && minutes == 60 {
        let start = (start_minutes / 30) as usize;
        if start + 1 < 48 {
            let first = changes.get(start).map_or("", String::as_str);
            let second = changes.get(start + 1).map_or("", String::as_str);
            if first != second {
                return half_change_classes(first, second, kinds);
            }
        }
    }
    let change = cell_change(Some(changes), start_minutes, minutes);
    if change.is_empty() {
        return String::new();
    }
    if let Some(ref mut set) = kinds {
        set.insert(change.to_owned());
    }
    format!("schedule-change-{change}")
}

/// The CSS classes of a cell whose two halves changed (alike or differently).
#[must_use]
pub fn half_change_classes(
    first: &str,
    second: &str,
    mut kinds: Option<&mut BTreeSet<String>>,
) -> String {
    if first == second {
        if first.is_empty() {
            return String::new();
        }
        if let Some(ref mut set) = kinds {
            set.insert(first.to_owned());
        }
        return format!("schedule-change-{first}");
    }
    let mut result = String::from("schedule-change-half");
    if !first.is_empty() {
        if let Some(ref mut set) = kinds {
            set.insert(first.to_owned());
        }
        result.push_str(" schedule-change-first-");
        result.push_str(first);
    }
    if !second.is_empty() {
        if let Some(ref mut set) = kinds {
            set.insert(second.to_owned());
        }
        result.push_str(" schedule-change-second-");
        result.push_str(second);
    }
    result
}

/// The HTML legend explaining change marks, listing only the kinds present.
#[must_use]
pub fn change_legend_html(kinds: &BTreeSet<String>) -> String {
    let shown: Vec<(&str, &str)> = CHANGE_KINDS
        .iter()
        .copied()
        .filter(|(kind, _)| kinds.contains(*kind))
        .collect();
    if shown.is_empty() {
        return String::new();
    }
    let mut result = String::from(
        "<div class=\"schedule-change-legend\"><span class=\"schedule-change-title\">Зміни в графіку:</span>",
    );
    for (kind, label) in shown {
        result.push_str("<span class=\"schedule-change-key\"><span class=\"schedule-change-swatch schedule-change-");
        result.push_str(kind);
        result.push_str("\"></span>");
        result.push_str(label);
        result.push_str("</span>");
    }
    result.push_str("</div>");
    result
}

/// Combine adjacent half-hours of the same kind, including the final 24:00 edge.
pub(crate) fn change_ranges(slots: &[String]) -> String {
    let clock = |h: usize| format!("{:02}:{:02}", h / 2, (h % 2) * 30);
    let mut html = String::new();
    let mut start = 0;
    while start < slots.len().min(48) {
        let kind = slots[start].as_str();
        let mut end = start + 1;
        while end < slots.len().min(48) && slots[end] == kind {
            end += 1;
        }
        let sign = match kind {
            "added" => "+",
            "removed" => "−",
            "changed" => "↔",
            _ => "",
        };
        if !sign.is_empty() {
            html.push_str(&format!(
                r#"<span class="delta-time delta-{kind}">{sign} {}–{}</span>"#,
                clock(start),
                clock(end)
            ));
        }
        start = end;
    }
    html
}

/// Stable lowercase SHA-256 fingerprint for image cache keys; empty without changes.
#[must_use]
pub fn fingerprint_changes(changes: Option<&BTreeMap<String, ScheduleDayChanges>>) -> String {
    let Some(changes) = changes else {
        return String::new();
    };
    if changes.is_empty() {
        return String::new();
    }
    let mut text = String::new();
    for (group, day) in changes {
        text.push_str(group);
        text.push('=');
        text.push_str(&day.previous.join(","));
        text.push('|');
        text.push_str(&day.changes.join(","));
        text.push(';');
    }
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Parses a stored summary string into 48 half-hour states (`yes`, `no`, `maybe`).
#[must_use]
pub fn halves_from_summary(summary: Option<&str>) -> Option<Vec<String>> {
    static INTERVAL_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^([0-9]{2}):(00|30)-([0-9]{2}):(00|30)$").ok());

    let trimmed = summary?.trim();
    if trimmed.is_empty() || trimmed == UNAVAILABLE_SUMMARY {
        return None;
    }
    let mut halves = vec!["yes".to_owned(); 48];
    if trimmed == NO_OUTAGES_SUMMARY {
        return Some(halves);
    }
    let interval_re = INTERVAL_RE.as_ref()?;
    for raw_part in trimmed.split(';') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let state = if part.starts_with("відключення:") {
            "no"
        } else if part.starts_with("можливі:") {
            "maybe"
        } else {
            return None;
        };
        let colon = part.find(':')?;
        let rest = part.get(colon + 1..)?;
        for raw_interval in rest.split(',') {
            let interval = raw_interval.trim();
            if interval.is_empty() {
                continue;
            }
            let caps = interval_re.captures(interval)?;
            let start = parse_hm(caps.get(1)?.as_str(), caps.get(2)?.as_str())?;
            let end = parse_hm(caps.get(3)?.as_str(), caps.get(4)?.as_str())?;
            if start > 1440 || end > 1440 || end <= start {
                return None;
            }
            for half in (start / 30)..(end / 30) {
                if let Some(slot) = halves.get_mut(half) {
                    *slot = state.to_owned();
                }
            }
        }
    }
    Some(halves)
}

fn parse_hm(hours: &str, minutes: &str) -> Option<usize> {
    let h: usize = hours.parse().ok()?;
    let m: usize = minutes.parse().ok()?;
    h.checked_mul(60)?.checked_add(m)
}

/// Compares two 48-slot half-hour arrays into a `ScheduleDayChanges` if any half-hour differs.
#[must_use]
pub fn compare_halves(
    previous: &[String],
    current: &[String],
    actual_current: Option<&[String]>,
) -> Option<ScheduleDayChanges> {
    if previous.len() != 48 || current.len() != 48 {
        return None;
    }
    let mut changes = Vec::with_capacity(48);
    for half in 0..48 {
        let prev = previous.get(half).map_or("unknown", String::as_str);
        let curr = current.get(half).map_or("unknown", String::as_str);
        let actual_mismatch = actual_current
            .and_then(|arr| arr.get(half))
            .is_some_and(|actual| actual != curr);
        if actual_mismatch {
            changes.push(String::new());
        } else {
            changes.push(change_kind_between(curr, Some(prev)).to_owned());
        }
    }
    let day = ScheduleDayChanges {
        previous: previous.to_vec(),
        changes,
    };
    if day.any() {
        Some(day)
    } else {
        None
    }
}

/// Compares two legacy summaries and ignores any current slots whose actual state differs.
#[must_use]
pub fn changes_from_summaries(
    previous: Option<&str>,
    current: Option<&str>,
    actual_current: Option<&[String]>,
) -> Option<ScheduleDayChanges> {
    let before = halves_from_summary(previous)?;
    let now = halves_from_summary(current)?;
    compare_halves(&before, &now, actual_current)
}

/// Encodes per-group 48 half-hour state arrays into the compact JSON digit string (`0`/`1`/`2`/`3`).
pub fn encode_halves(halves: &BTreeMap<String, Vec<String>>) -> Result<String, serde_json::Error> {
    let mut encoded = BTreeMap::new();
    for (group, slots) in halves {
        let digits: String = slots
            .iter()
            .map(|state| match state.as_str() {
                "yes" => '0',
                "no" => '1',
                "maybe" => '2',
                _ => '3',
            })
            .collect();
        encoded.insert(group.clone(), digits);
    }
    serde_json::to_string(&encoded)
}

/// Decodes a 48-char digit string (`0`..`3`) back into half-hour states.
#[must_use]
pub fn decode_halves(value: &str) -> Option<Vec<String>> {
    if value.len() != 48 || !value.bytes().all(|b| matches!(b, b'0'..=b'3')) {
        return None;
    }
    Some(
        value
            .bytes()
            .map(|b| match b {
                b'0' => "yes".to_owned(),
                b'1' => "no".to_owned(),
                b'2' => "maybe".to_owned(),
                _ => "unknown".to_owned(),
            })
            .collect(),
    )
}
