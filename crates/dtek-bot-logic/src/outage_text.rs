//! Pure Ukrainian notification, outage-key, house-outage, reminder, no-outages,
//! address/group label, and daily change-history formatting utilities.
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs`, `.HouseOutageNotifications.cs`,
//! `.ScheduleReminders.cs`, and `.NoOutagesDelivery.cs`.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::parsing::{
    sanitize_for_telegram_html, strip_outage_info_status_prefix, strip_outage_info_updated_suffix,
    try_normalize_manual_group_key,
};

/// Preserve the raw event key for coalescing. Only the displayed estimate may expire.
/// A time without a date must belong to the day of the operator observation.
pub(crate) fn current_estimate(
    row: &dtek_core::models::DtekDataApiSubscription,
    now: DateTime<Utc>,
) -> Option<String> {
    use chrono::{NaiveDateTime, NaiveTime};
    use dtek_core::time::KYIV_TZ;
    let outage = row.state.as_ref()?.get("outage")?;
    if row.is_stale || outage.get("reported").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    let explicit = outage
        .get("end_at")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let value = explicit
        .or_else(|| outage.get("end_text")?.as_str())?
        .trim();
    let local = if let Ok(d) = DateTime::parse_from_rfc3339(value) {
        d.with_timezone(&KYIV_TZ)
    } else if explicit.is_some() {
        return None;
    } else if let Some(dt) = ["%d.%m.%Y %H:%M", "%d.%m.%Y %H:%M:%S", "%Y-%m-%d %H:%M:%S"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(value, f).ok())
    {
        dt.and_local_timezone(KYIV_TZ).single()?
    } else {
        let checked = DateTime::parse_from_rfc3339(row.last_checked_at.as_deref()?)
            .ok()?
            .with_timezone(&KYIV_TZ);
        let time = NaiveTime::parse_from_str(value, "%H:%M").ok()?;
        checked
            .date_naive()
            .and_time(time)
            .and_local_timezone(KYIV_TZ)
            .single()?
    };
    if local.with_timezone(&Utc) <= now {
        return None;
    }
    let format = if local.date_naive() == now.with_timezone(&KYIV_TZ).date_naive() {
        "%H:%M"
    } else {
        "%d.%m.%Y %H:%M"
    };
    Some(local.format(format).to_string())
}

pub const NO_OUTAGES_NOTICE_CONTENT_HASH_PREFIX: &str = "no-outages-notice:";
pub const SOURCE_SYNC_ERROR_PREFIX: &str = "source-unavailable: ";
pub const OBSOLETE_GROUP_ERROR_PREFIX: &str = "obsolete-group: ";
pub const SOURCE_UNAVAILABLE_OWNER_NOTICE: &str =
    "⏳ Оновлюємо дані графіка. Повторимо перевірку автоматично.";
pub const STREET_SWAP_FAILURE_ERROR_PREFIX: &str =
    "Requested house is missing in DTEK response for both street variants.";

// ── Outage Info normalization & change key ───────────────────────────────────

/// Normalizes DTEK outage info text by trimming and stripping trailing `"Оновлено: ..."` suffixes.
#[must_use]
pub fn normalize_outage_info_text(text: Option<&str>) -> Option<String> {
    let raw = text?.trim();
    if raw.is_empty() {
        return None;
    }
    let stripped = strip_outage_info_updated_suffix(raw);
    let trimmed = stripped.trim_end_matches(';').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Returns `true` when `value` starts with a digit and contains both `'-'` and `':'` (time range segment).
#[must_use]
pub fn looks_like_outage_range_segment(value: &str) -> bool {
    let trimmed = value.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    first.is_ascii_digit() && trimmed.contains('-') && trimmed.contains(':')
}

/// Extracts the end-date portion after `" - "` from a DTEK outage range segment.
#[must_use]
pub fn try_extract_end_date_from_range_segment(range_segment: Option<&str>) -> Option<String> {
    let trimmed = range_segment?.trim();
    let idx = trimmed.find(" - ")?;
    let end = trimmed[idx + 3..].trim();
    (!end.is_empty()).then(|| end.to_string())
}

/// Builds the canonical change key (`"subtype"` or `"subtype|end_date"`), returning `None` if invalid.
#[must_use]
pub fn build_outage_info_change_key(
    outage_subtype: Option<&str>,
    outage_end_date: Option<&str>,
) -> Option<String> {
    let subtype = outage_subtype?.trim();
    if subtype.is_empty() || looks_like_outage_range_segment(subtype) {
        return None;
    }
    match outage_end_date.map(str::trim).filter(|s| !s.is_empty()) {
        Some(end) => Some(format!("{subtype}|{end}")),
        None => Some(subtype.to_string()),
    }
}

/// Extracts the canonical change key from a semicolon-delimited DTEK `outage_info` string.
#[must_use]
pub fn extract_outage_info_change_key(outage_info_text: Option<&str>) -> Option<String> {
    let normalized = normalize_outage_info_text(outage_info_text)?;
    let segments: Vec<&str> = normalized
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let subtype = *segments.first()?;
    if subtype.is_empty() || looks_like_outage_range_segment(subtype) {
        return None;
    }
    let end_date = segments
        .get(1)
        .and_then(|seg| try_extract_end_date_from_range_segment(Some(*seg)));
    build_outage_info_change_key(Some(subtype), end_date.as_deref())
}

/// Determines whether DTEK outage info meaningfully changed between two observations.
#[must_use]
pub fn has_outage_info_changed(
    previous_change_key: Option<&str>,
    current_change_key: Option<&str>,
    previous_info: Option<&str>,
    current_info: Option<&str>,
) -> bool {
    let Some(curr_key) = current_change_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if previous_change_key.map(str::trim) == Some(curr_key) {
        return false;
    }
    let prev_norm =
        normalize_outage_info_text(previous_info).map(|t| strip_outage_info_status_prefix(&t));
    let curr_norm =
        normalize_outage_info_text(current_info).map(|t| strip_outage_info_status_prefix(&t));
    prev_norm != curr_norm
}

// ── No-Outages notices & hashes ──────────────────────────────────────────────

/// Returns `true` if a `DayMessageState`'s `content_hash` marks a no-outages text notice.
#[must_use]
pub fn is_no_outages_notice_content_hash(content_hash: Option<&str>) -> bool {
    content_hash.is_some_and(|h| {
        !h.trim().is_empty() && h.starts_with(NO_OUTAGES_NOTICE_CONTENT_HASH_PREFIX)
    })
}

/// Prefixes a schedule hash for a no-outages notice record.
#[must_use]
pub fn build_no_outages_notice_content_hash(content_hash: &str) -> String {
    format!(
        "{NO_OUTAGES_NOTICE_CONTENT_HASH_PREFIX}{}",
        content_hash.trim()
    )
}

/// Prefixes a schedule hash for an advance tomorrow no-outages notification.
#[must_use]
pub fn build_advance_no_outages_notification_hash(schedule_hash: &str) -> String {
    format!("advance-no-outages:{schedule_hash}")
}

/// Formats the initial "no outages today" notice.
#[must_use]
pub fn build_no_outages_today_notification_text(address_label: &str) -> String {
    const MSG: &str = "✅ На сьогодні відключень за графіком немає.";
    let trimmed = address_label.trim();
    if trimmed.is_empty() {
        MSG.to_string()
    } else {
        format!("🏠 {}\n{MSG}", sanitize_for_telegram_html(trimmed))
    }
}

/// Formats the "schedule updated: no outages expected" notice.
#[must_use]
pub fn build_no_outages_schedule_update_text(
    address_label: Option<&str>,
    day_label: Option<&str>,
) -> String {
    let day = if day_label == Some("На завтра") {
        "на завтра"
    } else {
        "на сьогодні"
    };
    let msg = format!("✅ Графік оновлено: {day} відключень за графіком не очікується.");
    match address_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr) => format!("🏠 {}\n{msg}", sanitize_for_telegram_html(addr)),
        None => msg,
    }
}

/// Formats the advance "tomorrow schedule published — no outages planned" notice.
#[must_use]
pub fn build_advance_no_outages_notification_text(address_label: Option<&str>) -> String {
    const MSG: &str = "✅ Графік на завтра опубліковано — відключень не заплановано.";
    match address_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr) => format!("🏠 {}\n{MSG}", sanitize_for_telegram_html(addr)),
        None => MSG.to_string(),
    }
}

/// Prepends `🏠 <address>\n` when `include_address` is `true` and `address_label` is non-empty.
#[must_use]
pub fn attach_address_to_schedule_notification(
    message: &str,
    address_label: &str,
    include_address: bool,
) -> String {
    let trimmed = address_label.trim();
    if !include_address || trimmed.is_empty() {
        return message.to_string();
    }
    format!("🏠 {}\n{message}", sanitize_for_telegram_html(trimmed))
}

/// Normalizes a schedule slots summary string for strict change notifications (`"невідомо"`, `"немає"`).
#[must_use]
pub fn normalize_schedule_summary_for_strict_notification(summary: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return "невідомо".to_string();
    }
    let lowered = trimmed.to_lowercase();
    let stripped = if let Some(rest) = lowered.strip_prefix("відключення: ") {
        let prefix_chars = "відключення: ".chars().count();
        let _ = rest;
        trimmed
            .chars()
            .skip(prefix_chars)
            .collect::<String>()
            .trim()
            .to_string()
    } else {
        trimmed.to_string()
    };
    let stripped_lower = stripped.to_lowercase();
    if stripped_lower == "без актуальних відключень"
        || stripped_lower == "відключень за графіком не очікується"
    {
        return "немає".to_string();
    }
    stripped
}

// ── House Outage Notification formatting ─────────────────────────────────────

/// Minimal view of a house outage observation for Ukrainian notification rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseOutageNoticeView {
    pub reported: bool,
    pub kind: Option<String>,
    pub sub_type: Option<String>,
    pub reason: Option<String>,
    pub start_text: Option<String>,
    pub end_text: Option<String>,
    pub is_only_restoration_time_change: bool,
}

/// Builds the Telegram HTML notification text for a DTEK house outage event.
///
/// Matches `TelegramChannelOutageBotHostedService.HouseOutageNotifications.cs:147-177`.
#[must_use]
pub fn build_house_outage_notification_text(
    address_label: &str,
    current: &HouseOutageNoticeView,
    previously_delivered: Option<&HouseOutageNoticeView>,
) -> String {
    let mut text = if address_label.trim().is_empty() {
        String::new()
    } else {
        format!("🏠 {}\n", sanitize_for_telegram_html(address_label))
    };
    if !current.reported {
        let outage_kind = match previously_delivered.and_then(|p| p.kind.as_deref()) {
            Some("emergency") => "аварійного відключення",
            Some("stabilization") => "стабілізаційного відключення",
            Some("planned") => "планового відключення",
            _ => "відключення",
        };
        text.push_str(&format!("ℹ️ За даними ДТЕК, {outage_kind} вже немає."));
        return text;
    }

    let restoration_only = current.is_only_restoration_time_change;
    let headline = if restoration_only {
        if current
            .end_text
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            "ℹ️ ДТЕК прибрав орієнтовний час відновлення."
        } else {
            "ℹ️ ДТЕК змінив орієнтовний час відновлення."
        }
    } else if previously_delivered.is_some_and(|p| p.reported) {
        "ℹ️ ДТЕК оновив інформацію про відключення за адресою."
    } else {
        "⚠️ ДТЕК повідомляє про відключення за адресою."
    };
    text.push_str(headline);
    text.push('\n');

    let reason = current
        .sub_type
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| current.reason.as_deref().filter(|s| !s.trim().is_empty()));
    if let Some(r) = reason {
        text.push_str("Причина: ");
        text.push_str(&sanitize_for_telegram_html(r));
        text.push('\n');
    }
    if let Some(start) = current
        .start_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        text.push_str("Початок за даними ДТЕК: ");
        text.push_str(&sanitize_for_telegram_html(start));
        text.push('\n');
    }
    if restoration_only {
        if let Some(prev_end) = previously_delivered
            .and_then(|p| p.end_text.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            text.push_str("Попередній прогноз: ");
            text.push_str(&sanitize_for_telegram_html(prev_end));
            text.push('\n');
        }
    }
    if let Some(end) = current.end_text.as_deref().filter(|s| !s.trim().is_empty()) {
        text.push_str("Орієнтовне завершення: ");
        text.push_str(&sanitize_for_telegram_html(end));
        text.push('\n');
    } else if current.reported {
        text.push_str("Актуального прогнозу відновлення поки немає.\n");
    }

    text.trim_end().to_string()
}

// ── Schedule Reminder formatting ─────────────────────────────────────────────

/// Builds the Telegram HTML reminder message (`⏰ <label>\nЗа <N> хв — вимкнення за графіком.\nПлановий період: HH:mm–...`).
///
/// Matches `TelegramChannelOutageBotHostedService.ScheduleReminders.cs:172-182`.
#[must_use]
pub fn build_schedule_reminder_text(
    label: &str,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> String {
    let start_local = start_utc.with_timezone(&tz);
    let end_local = end_utc.with_timezone(&tz);
    let remaining_secs = (start_utc - now_utc).num_seconds();
    let minutes = ((remaining_secs + 59) / 60).max(1);
    let end_text = if start_local.date_naive() == end_local.date_naive() {
        end_local.format("%H:%M").to_string()
    } else {
        end_local.format("%d.%m %H:%M").to_string()
    };
    format!(
        "⏰ {}\nЗа {minutes} хв — вимкнення за графіком.\nПлановий період: {}–{end_text}.",
        sanitize_for_telegram_html(label),
        start_local.format("%H:%M")
    )
}

// ── Group, Address & Day Label formatting ────────────────────────────────────

/// Extracts `"3.2"` from `"GPV3.2"` or `"Група 3.2"`.
#[must_use]
pub fn try_extract_group_number(value: Option<&str>) -> Option<String> {
    if let Some(key) = value.filter(|key| dtek_core::regions::is_whole_queue(key)) {
        return Some(key[3..].into());
    }
    let normalized = try_normalize_manual_group_key(value?)?;
    normalized.strip_prefix("GPV").map(str::to_string)
}

/// Formats `"GPV3.2"` -> `"Група 3.2"`.
#[must_use]
pub fn build_manual_group_label(group_key: &str) -> String {
    match try_extract_group_number(Some(group_key)) {
        Some(num) => format!("Група {num}"),
        None => group_key.trim().to_string(),
    }
}

/// Formats `"GPV3.2"` with an optional power line label (`"Група 3.2 (лінія 2)"`).
#[must_use]
pub fn build_group_label_with_line(group_key: &str, line_label: Option<&str>) -> String {
    let base = build_manual_group_label(group_key);
    match line_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(line) => format!("{base} ({line})"),
        None => base,
    }
}

/// Builds a human-readable address label from `(region_name, city, street, house)`.
#[must_use]
pub fn build_address_label(region_name: &str, city: &str, street: &str, house: &str) -> String {
    let parts: Vec<&str> = [region_name, city, street, house]
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    parts.join(", ")
}

/// Builds a label for a group-only subscription (`"Київ, Група 3.2"`).
#[must_use]
pub fn build_group_only_address_label(region_name: Option<&str>, group_key: &str) -> String {
    let group_label = build_manual_group_label(group_key);
    match region_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(region) => format!("{region}, {group_label}"),
        None => group_label,
    }
}

/// Resolves `"На сьогодні"` / `"На завтра"` / `None` for a Unix day epoch in `tz`.
#[must_use]
pub fn resolve_publish_day_label(
    day_epoch: i64,
    tz: Tz,
    published_at_utc: DateTime<Utc>,
) -> Option<&'static str> {
    let target = DateTime::<Utc>::from_timestamp(day_epoch, 0)?
        .with_timezone(&tz)
        .date_naive();
    let today = published_at_utc.with_timezone(&tz).date_naive();
    let delta = (target - today).num_days();
    match delta {
        0 => Some("На сьогодні"),
        1 => Some("На завтра"),
        _ => None,
    }
}

/// Prepends the schedule-update banner (`🔄 Оновлення графіка на сьогодні...`) when replacing a day post.
#[must_use]
pub fn prepend_schedule_update_banner(
    caption: &str,
    publish_day_label: Option<&str>,
    is_updated: bool,
) -> String {
    if !is_updated {
        return caption.to_string();
    }
    let day = match publish_day_label {
        Some("На завтра") => "на завтра",
        Some("На сьогодні") => "на сьогодні",
        _ => "",
    };
    let banner = if day.is_empty() {
        "🔄 <b>Графік оновлено</b>".to_string()
    } else {
        format!("🔄 <b>Графік {day} оновлено</b>")
    };
    if caption.trim().is_empty() {
        banner
    } else {
        format!("{banner}\n\n{caption}")
    }
}

/// Checks whether a saved `last_sync_error` indicates a per-subscription personal tracking pause
/// or removal in Data API rather than a regional provider outage.
#[must_use]
pub fn is_personal_tracking_inactive_error(error: Option<&str>) -> bool {
    let Some(raw) = error.map(str::trim) else {
        return false;
    };
    let trimmed = raw
        .strip_prefix(SOURCE_SYNC_ERROR_PREFIX)
        .map(str::trim)
        .unwrap_or(raw);
    trimmed == "Адресу ще не підключено до відстеження."
        || trimmed == "Відстеження адреси призупинено."
}

/// Checks whether a saved `last_sync_error` indicates an obsolete group removed from the region schedule.
#[must_use]
pub fn is_obsolete_group_error(error: Option<&str>) -> bool {
    error
        .map(str::trim)
        .is_some_and(|trimmed| trimmed.starts_with(OBSOLETE_GROUP_ERROR_PREFIX))
}

/// Checks whether a saved `last_sync_error` came from the Rust placeholder legacy scraper.
#[must_use]
pub fn is_placeholder_scraper_error(error: Option<&str>) -> bool {
    error
        .map(str::trim)
        .is_some_and(|trimmed| trimmed.contains("Direct DTEK browser scraping is not implemented"))
}

/// Checks whether a saved `last_sync_error` is a transient source-unavailable error.
#[must_use]
pub fn is_source_sync_error(error: Option<&str>) -> bool {
    let Some(trimmed) = error.map(str::trim) else {
        return false;
    };
    if is_personal_tracking_inactive_error(Some(trimmed))
        || is_obsolete_group_error(Some(trimmed))
        || is_placeholder_scraper_error(Some(trimmed))
    {
        return false;
    }
    trimmed.starts_with(SOURCE_SYNC_ERROR_PREFIX)
        || trimmed.starts_with("Could not read DisconSchedule payload from page")
        || trimmed.starts_with("Schedule data is unavailable for day")
}

/// Keep API descriptions and Unix day keys in diagnostics only.
pub(crate) fn publication_error_notice(error: &str) -> Option<&'static str> {
    let detail = error
        .trim()
        .strip_prefix("Telegram publish failed for day ")?;
    if detail.contains("message to be replied not found")
        || detail.contains("message to be replied to not found")
    {
        Some("Попередній допис недоступний. Бот повторить спробу надіслати графік.")
    } else {
        Some("Telegram не підтвердив публікацію графіка. Перевірте, чи з’явився допис у чаті.")
    }
}

/// Formats a sync error for display to subscription owners.
#[must_use]
pub fn describe_sync_error_for_owner(error: &str) -> String {
    if is_source_sync_error(Some(error)) || is_placeholder_scraper_error(Some(error)) {
        SOURCE_UNAVAILABLE_OWNER_NOTICE.to_string()
    } else if let Some(rest) = error.trim().strip_prefix(OBSOLETE_GROUP_ERROR_PREFIX) {
        rest.trim().to_string()
    } else if let Some(notice) = publication_error_notice(error) {
        notice.to_string()
    } else {
        error.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn publication_errors_do_not_expose_day_keys_or_raw_telegram_errors() {
        for detail in ["message to be replied not found", "invalid photo"] {
            let raw = format!("Telegram publish failed for day 1700000000. Bad Request: {detail}");
            let notice = describe_sync_error_for_owner(&raw);
            assert!(!notice.contains("1700000000"));
            assert!(!notice.contains("Bad Request"));
            assert!(!notice.contains(detail));
            assert!(notice.contains("графік"));
        }
    }

    #[test]
    fn outage_info_key_extraction_and_change_detection() {
        let info = "Стабілізаційне відключення; 01.05.2026 09:00 - 01.05.2026 12:00; Оновлено: 08:55 01.05.2026";
        assert_eq!(
            extract_outage_info_change_key(Some(info)),
            Some("Стабілізаційне відключення|01.05.2026 12:00".into())
        );
        assert!(!has_outage_info_changed(
            Some("Стабілізаційне відключення|01.05.2026 12:00"),
            Some("Стабілізаційне відключення|01.05.2026 12:00"),
            Some(info),
            Some(info)
        ));
        assert!(has_outage_info_changed(
            Some("Стабілізаційне відключення|01.05.2026 12:00"),
            Some("Стабілізаційне відключення|01.05.2026 14:00"),
            Some(info),
            Some("Стабілізаційне відключення; 01.05.2026 09:00 - 01.05.2026 14:00")
        ));
    }

    #[test]
    fn house_outage_text_matches_emergency_and_restoration_variants() {
        let current = HouseOutageNoticeView {
            reported: true,
            kind: Some("emergency".into()),
            sub_type: Some("Екстрені відключення".into()),
            reason: None,
            start_text: Some("10:00".into()),
            end_text: Some("14:00".into()),
            is_only_restoration_time_change: false,
        };
        let text = build_house_outage_notification_text("Київ, Хрещатик, 1", &current, None);
        assert!(text.contains("⚠️ ДТЕК повідомляє про відключення за адресою."));
        assert!(text.contains("Причина: Екстрені відключення"));
        assert!(text.contains("Орієнтовне завершення: 14:00"));

        let cleared = HouseOutageNoticeView {
            reported: false,
            kind: None,
            sub_type: None,
            reason: None,
            start_text: None,
            end_text: None,
            is_only_restoration_time_change: false,
        };
        let cleared_text =
            build_house_outage_notification_text("Київ, Хрещатик, 1", &cleared, Some(&current));
        assert!(cleared_text.contains("аварійного відключення вже немає."));
    }

    #[test]
    fn reminder_text_formats_kyiv_time_and_rounded_minutes() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 8, 45, 30).unwrap();
        let start = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 6, 1, 12, 30, 0).unwrap();
        let text =
            build_schedule_reminder_text("Київ, вул. 1", start, end, chrono_tz::Europe::Kyiv, now);
        assert!(text.contains("За 15 хв — вимкнення за графіком."));
        assert!(text.contains("Плановий період: 12:00–15:30."));
    }

    #[test]
    fn placeholder_scraper_error_is_non_regional_but_friendly_for_owner() {
        let err = "source-unavailable: Direct DTEK browser scraping is not implemented in the Rust worker; configure DtekDataApi instead.";
        assert!(is_placeholder_scraper_error(Some(err)));
        assert!(!is_source_sync_error(Some(err)));
        assert_eq!(
            describe_sync_error_for_owner(err),
            SOURCE_UNAVAILABLE_OWNER_NOTICE
        );
    }
}

#[cfg(test)]
mod estimate_tests {
    use super::*;
    use dtek_core::models::DtekDataApiSubscription;
    use serde_json::json;

    #[test]
    fn expired_estimates_never_roll_over_into_another_day() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = "2026-12-12T14:30:00Z".parse::<DateTime<Utc>>()?;
        let mut row = DtekDataApiSubscription {
            last_checked_at: Some("2026-12-12T14:29:00Z".into()),
            ..Default::default()
        };
        for (text, instant, expected) in [
            ("16:30", None, None),
            ("17:00", None, Some("17:00")),
            ("19:00", Some("2026-12-12T14:30:00Z"), None),
            (
                "19:00",
                Some("2026-12-13T00:30:00Z"),
                Some("13.12.2026 02:30"),
            ),
            ("13.12.2026 00:10", None, Some("13.12.2026 00:10")),
            ("23:00", Some("invalid"), None),
        ] {
            row.state = Some(json!({"outage":{"reported":true,"end_text":text,"end_at":instant}}));
            assert_eq!(current_estimate(&row, now).as_deref(), expected);
        }
        row.state = Some(json!({"outage":{"reported":true,"end_text":"23:00"}}));
        row.last_checked_at = Some("2026-12-11T14:00:00Z".into());
        assert!(current_estimate(&row, now).is_none());
        Ok(())
    }
}
