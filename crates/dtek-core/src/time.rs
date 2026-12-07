use std::str::FromStr;

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc, Weekday,
};
use chrono_tz::Tz;

use crate::error::CoreError;

/// Default Ukraine timezone (`Europe/Kyiv`).
pub const KYIV_TZ: Tz = chrono_tz::Europe::Kyiv;

/// `.NET` `DateTime.Ticks` value corresponding to Unix epoch `1970-01-01T00:00:00Z`.
/// Each tick is 100 nanoseconds (`10_000_000` ticks per second).
pub const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

/// Number of `.NET` ticks per second.
pub const DOTNET_TICKS_PER_SECOND: i64 = 10_000_000;

/// `.NET` `DateTimeOffset.MaxValue.ToUnixTimeSeconds()` (`9999-12-31T23:59:59Z`).
pub const DOTNET_MAX_UNIX_SECONDS: i64 = 253_402_300_799;

/// Resolves an IANA or Windows timezone identifier, supporting `"Europe/Kyiv"`,
/// `"Europe/Kiev"`, and Windows `"FLE Standard Time"`.
/// Fails closed on empty/whitespace input so quota midnight-reset stores cannot silently drift.
pub fn try_resolve_timezone(tz_id: &str) -> Result<Tz, CoreError> {
    let trimmed = tz_id.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidTimeZone(String::new()));
    }
    if trimmed.eq_ignore_ascii_case("Europe/Kyiv")
        || trimmed.eq_ignore_ascii_case("Europe/Kiev")
        || trimmed.eq_ignore_ascii_case("FLE Standard Time")
    {
        return Ok(KYIV_TZ);
    }
    if trimmed.eq_ignore_ascii_case("UTC") || trimmed.eq_ignore_ascii_case("Etc/UTC") {
        return Ok(chrono_tz::UTC);
    }
    Tz::from_str(trimmed).map_err(|_| CoreError::InvalidTimeZone(trimmed.to_string()))
}

/// Resolves a timezone identifier, falling back to `Europe/Kyiv` if unknown.
pub fn resolve_timezone_or_kyiv(tz_id: &str) -> Tz {
    try_resolve_timezone(tz_id).unwrap_or(KYIV_TZ)
}

/// Converts a UTC `DateTime` to `.NET` `DateTime.Ticks` (100-nanosecond intervals since `0001-01-01T00:00:00Z`).
pub fn datetime_to_dotnet_ticks(dt: DateTime<Utc>) -> i64 {
    let secs = dt.timestamp();
    let subsec_ticks = i64::from(dt.timestamp_subsec_nanos() / 100);
    DOTNET_UNIX_EPOCH_TICKS
        .saturating_add(secs.saturating_mul(DOTNET_TICKS_PER_SECOND))
        .saturating_add(subsec_ticks)
}

/// Converts `.NET` UTC ticks back to `DateTime<Utc>`.
pub fn dotnet_ticks_to_datetime(ticks: i64) -> Option<DateTime<Utc>> {
    let since_unix = ticks.checked_sub(DOTNET_UNIX_EPOCH_TICKS)?;
    let secs = since_unix.div_euclid(DOTNET_TICKS_PER_SECOND);
    let rem_ticks = since_unix.rem_euclid(DOTNET_TICKS_PER_SECOND);
    let nanos = u32::try_from(rem_ticks * 100).ok()?;
    DateTime::<Utc>::from_timestamp(secs, nanos)
}

/// Formats a UTC timestamp in `.NET` round-trip `"O"` format (`YYYY-MM-DDTHH:MM:SS.fffffff+00:00`),
/// matching `DateTimeOffset.UtcNow.ToString("O", CultureInfo.InvariantCulture)`.
pub fn format_iso8601_o(dt: DateTime<Utc>) -> String {
    let frac7 = dt.timestamp_subsec_nanos() / 100;
    format!("{}.{:07}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), frac7)
}

/// Parses an audit timestamp string into `.NET` UTC ticks, matching
/// `ResolvedAddressScheduleSqliteStore.AuditTimestampTicks` exactly.
///
/// Requires an uppercase `'T'` separator and an explicit UTC offset (`'Z'` or `[+-]HH:MM`).
pub fn audit_utc_ticks(value: Option<&str>) -> Option<i64> {
    let raw = value?;
    if raw.trim().is_empty() || !raw.contains('T') {
        return None;
    }
    let text = raw.trim();
    let bytes = text.as_bytes();
    let explicit_offset = bytes.last() == Some(&b'Z')
        || (bytes.len() >= 6
            && matches!(bytes[bytes.len() - 6], b'+' | b'-')
            && bytes[bytes.len() - 3] == b':');
    if !explicit_offset {
        return None;
    }
    let parsed = DateTime::parse_from_rfc3339(text).ok()?;
    Some(datetime_to_dotnet_ticks(parsed.with_timezone(&Utc)))
}

/// Converts a wall-clock local `NaiveDateTime` in `tz` to UTC using the exact DST semantics
/// of `ScheduleReminderPlanner.ToUtc`:
/// - Unambiguous time -> exact UTC instant.
/// - Autumn overlap (ambiguous time) -> earlier UTC instant (larger UTC offset, e.g. `+03:00` EEST),
///   so reminders fire early rather than being lost.
/// - Spring gap (non-existent wall-clock time) -> shifts forward by the gap using the UTC offset
///   from 6 hours earlier (e.g. `03:30` with EET `+02:00` -> `01:30Z` = `04:30 EEST`).
pub fn local_to_utc_lenient(local: NaiveDateTime, tz: Tz) -> DateTime<Utc> {
    match tz.from_local_datetime(&local) {
        LocalResult::Single(dt) => dt.with_timezone(&Utc),
        LocalResult::Ambiguous(earliest, _latest) => earliest.with_timezone(&Utc),
        LocalResult::None => {
            let probe = local - Duration::hours(6);
            let offset_secs = match tz.from_local_datetime(&probe) {
                LocalResult::Single(dt) => dt.offset().fix_offset_secs(),
                LocalResult::Ambiguous(earliest, _) => earliest.offset().fix_offset_secs(),
                LocalResult::None => 0,
            };
            let utc_naive = local - Duration::seconds(i64::from(offset_secs));
            Utc.from_utc_datetime(&utc_naive)
        }
    }
}

/// Helper trait to read total seconds east of UTC from a `chrono::Offset`.
trait OffsetSeconds {
    fn fix_offset_secs(&self) -> i32;
}

impl<O: chrono::Offset> OffsetSeconds for O {
    fn fix_offset_secs(&self) -> i32 {
        self.fix().local_minus_utc()
    }
}

/// Computes the Unix timestamp (seconds) of `00:00:00` local time on `date` in `tz`.
pub fn local_day_epoch(date: NaiveDate, tz: Tz) -> i64 {
    let midnight = date.and_hms_opt(0, 0, 0).unwrap_or_default();
    local_to_utc_lenient(midnight, tz).timestamp()
}

/// Converts a UTC timestamp to the local `NaiveDate` in `tz`.
pub fn utc_to_local_date(dt: DateTime<Utc>, tz: Tz) -> NaiveDate {
    dt.with_timezone(&tz).date_naive()
}

/// Ukrainian (`uk-UA`) lowercase weekday name matching `.NET` ICU `dddd`.
/// Note: Friday uses Unicode modifier letter apostrophe `U+02BC` (`пʼятниця`), matching .NET ICU.
pub fn ukrainian_weekday(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "понеділок",
        Weekday::Tue => "вівторок",
        Weekday::Wed => "середа",
        Weekday::Thu => "четвер",
        Weekday::Fri => "п\u{02bc}ятниця",
        Weekday::Sat => "субота",
        Weekday::Sun => "неділя",
    }
}

/// Ukrainian (`uk-UA`) genitive month name matching `.NET` ICU `d MMMM yyyy`.
pub fn ukrainian_month_genitive(month: u32) -> &'static str {
    match month {
        1 => "січня",
        2 => "лютого",
        3 => "березня",
        4 => "квітня",
        5 => "травня",
        6 => "червня",
        7 => "липня",
        8 => "серпня",
        9 => "вересня",
        10 => "жовтня",
        11 => "листопада",
        12 => "грудня",
        _ => "",
    }
}

/// Formats `date` as `d MMMM yyyy` in Ukrainian (`uk-UA`), e.g. `"5 січня 2026"`.
pub fn format_ukrainian_day_month_year(date: NaiveDate) -> String {
    format!(
        "{} {} {}",
        date.day(),
        ukrainian_month_genitive(date.month()),
        date.year()
    )
}

/// Formats `date` as `dd.MM.yyyy`.
pub fn format_dd_mm_yyyy(date: NaiveDate) -> String {
    format!("{:02}.{:02}.{:04}", date.day(), date.month(), date.year())
}
