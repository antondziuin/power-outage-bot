use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use url::Url;

use crate::error::{StorageError, StorageResult};

/// .NET `DateTime.Ticks` value at Unix epoch `1970-01-01T00:00:00Z` (100ns units since `0001-01-01`).
pub const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

/// Maximum valid Telegram user / bot ID (exclusive): `2^52`.
pub const MAX_TELEGRAM_ID_EXCLUSIVE: i64 = 4_503_599_627_370_496;

/// Converts a UTC timestamp to `.NET` UTC ticks (100ns intervals since `0001-01-01T00:00:00Z`).
pub fn datetime_to_dotnet_utc_ticks(dt: DateTime<Utc>) -> Option<i64> {
    let sec_ticks = dt.timestamp().checked_mul(10_000_000)?;
    let sub_ticks = i64::from(dt.timestamp_subsec_nanos() / 100);
    DOTNET_UNIX_EPOCH_TICKS
        .checked_add(sec_ticks)?
        .checked_add(sub_ticks)
}

/// Strict explicit-offset RFC 3339 parser matching C# `AuditTimestampTicks`:
/// - Rejects empty/whitespace strings and strings without uppercase `'T'`.
/// - Trims whitespace and requires explicit uppercase `'Z'` or `[+-]HH:MM` offset.
/// - Converts the parsed instant into `.NET` UTC ticks.
pub fn audit_timestamp_ticks(value: &str) -> Option<i64> {
    if value.trim().is_empty() || !value.contains('T') {
        return None;
    }
    let text = value.trim();
    if text.contains(' ') {
        return None;
    }
    let bytes = text.as_bytes();
    let explicit_offset = text.ends_with('Z')
        || (bytes.len() >= 6
            && matches!(bytes.get(bytes.len().saturating_sub(6)), Some(b'+' | b'-'))
            && matches!(bytes.get(bytes.len().saturating_sub(3)), Some(b':')));
    if !explicit_offset {
        return None;
    }
    let parsed = DateTime::parse_from_rfc3339(text).ok()?;
    // .NET DateTimeOffset restricts UTC offsets to [-14:00, +14:00].
    if parsed.offset().local_minus_utc().abs() > 14 * 3600 {
        return None;
    }
    datetime_to_dotnet_utc_ticks(parsed.with_timezone(&Utc))
}

/// Formats a UTC instant identically to C# `DateTimeOffset.ToString("O")` (`+00:00` suffix, 7 fractional digits).
pub fn format_dotnet_offset_o(dt: DateTime<Utc>) -> String {
    let sub_ticks = (dt.timestamp_subsec_nanos() / 100) % 10_000_000;
    format!("{}.{:07}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), sub_ticks)
}

/// Formats a `DateTime<FixedOffset>` identically to C# `DateTimeOffset.ToString("O")` (preserving offset).
pub fn format_dotnet_fixed_o(dt: DateTime<FixedOffset>) -> String {
    let sub_ticks = (dt.timestamp_subsec_nanos() / 100) % 10_000_000;
    let total_secs = dt.offset().local_minus_utc();
    let sign = if total_secs < 0 { '-' } else { '+' };
    let abs_secs = total_secs.unsigned_abs();
    let hours = abs_secs / 3600;
    let mins = (abs_secs % 3600) / 60;
    format!(
        "{}.{:07}{}{:02}:{:02}",
        dt.format("%Y-%m-%dT%H:%M:%S"),
        sub_ticks,
        sign,
        hours,
        mins
    )
}

/// Formats a UTC instant identically to C# `DateTimeOffset.UtcDateTime.ToString("O")` (`Z` suffix, 7 fractional digits).
pub fn format_dotnet_utc_o(dt: DateTime<Utc>) -> String {
    let sub_ticks = (dt.timestamp_subsec_nanos() / 100) % 10_000_000;
    format!("{}.{:07}Z", dt.format("%Y-%m-%dT%H:%M:%S"), sub_ticks)
}

/// Parses a `.NET` round-trip (`"O"`) or ISO-8601 timestamp string into `DateTime<Utc>`.
/// Accepts explicit offset (`Z`, `+HH:MM`, `-HH:MM`) and falls back to naive UTC (`AssumeUniversal`).
pub fn parse_dotnet_datetime_utc(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive));
    }
    None
}

/// Parses a `.NET` round-trip (`"O"`) timestamp preserving its offset when present.
pub fn parse_dotnet_datetime_fixed(raw: &str) -> Option<DateTime<FixedOffset>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt);
    }
    parse_dotnet_datetime_utc(trimmed).map(|dt| dt.fixed_offset())
}

/// Parses an optional raw timestamp string into UTC, returning `fallback` if null/empty/malformed.
pub fn parse_dotnet_datetime_or(raw: Option<&str>, fallback: DateTime<Utc>) -> DateTime<Utc> {
    raw.and_then(parse_dotnet_datetime_utc).unwrap_or(fallback)
}

/// Computes UPPERCASE 64-char SHA-256 hex (matches C# `Convert.ToHexString(SHA256.HashData(...))`).
pub fn sha256_hex_upper(bytes: &[u8]) -> String {
    hex::encode_upper(Sha256::digest(bytes))
}

/// Computes lowercase 64-char SHA-256 hex (matches C# `Convert.ToHexString(SHA256.HashData(...)).ToLowerInvariant()`).
pub fn sha256_hex_lower(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Generates a 43-character URL-safe unpadded base64 token from 32 CSPRNG bytes.
pub fn generate_base64url_token_32() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Checks if a token is a well-formed 43-character base64url token (`[A-Za-z0-9_-]{43}`).
pub fn is_well_formed_token_43(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validates a Telegram user/bot ID is strictly in `1..2^52`.
pub fn validate_telegram_id(id: i64) -> StorageResult<()> {
    if id <= 0 || id >= MAX_TELEGRAM_ID_EXCLUSIVE {
        return Err(StorageError::InvalidArgument(
            "Telegram ID must be between 1 and 2^52-1.".to_owned(),
        ));
    }
    Ok(())
}

/// Validates and canonicalizes a Data API base URL identically to `BotDataApiStateStore.CanonicalBootstrapApiUrl`.
pub fn canonical_bootstrap_api_url(api_base_url: &str) -> StorageResult<String> {
    let parsed = Url::parse(api_base_url).map_err(|_| {
        StorageError::InvalidArgument(
            "Bootstrap API base must be an absolute HTTPS URL without credentials, query or fragment.".to_owned(),
        )
    })?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.host_str().is_none()
    {
        return Err(StorageError::InvalidArgument(
            "Bootstrap API base must be an absolute HTTPS URL without credentials, query or fragment.".to_owned(),
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Writes a JSON string literal escaped identically to .NET `System.Text.Json.JsonSerializer`
/// with default `JavaScriptEncoder.Default` (used for exact C# SHA-256 hash compatibility).
pub fn push_dotnet_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\u0022"),
            '&' => out.push_str("\\u0026"),
            '\'' => out.push_str("\\u0027"),
            '+' => out.push_str("\\u002B"),
            '<' => out.push_str("\\u003C"),
            '>' => out.push_str("\\u003E"),
            '`' => out.push_str("\\u0060"),
            c if (c as u32) >= 0x20 && (c as u32) <= 0x7E => out.push(c),
            c => {
                let mut utf16 = [0u16; 2];
                for code_unit in c.encode_utf16(&mut utf16) {
                    let _ = write!(out, "\\u{:04X}", code_unit);
                }
            }
        }
    }
    out.push('"');
}

/// Resolves a configured quota time zone ID strictly without ever falling back to UTC or local time.
/// Supports the Kyiv aliases (`FLE Standard Time`, `Europe/Kyiv`, `Europe/Kiev`) plus any valid IANA zone.
pub fn resolve_strict_timezone(configured_id: &str) -> StorageResult<Tz> {
    let trimmed = configured_id.trim();
    if trimmed.is_empty() {
        return Err(StorageError::TimeZoneNotFound(
            "A time zone is required for the GPT daily quota.".to_owned(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("FLE Standard Time")
        || trimmed.eq_ignore_ascii_case("Europe/Kyiv")
        || trimmed.eq_ignore_ascii_case("Europe/Kiev")
    {
        return Ok(chrono_tz::Europe::Kyiv);
    }
    if let Ok(tz) = trimmed.parse::<Tz>() {
        return Ok(tz);
    }
    for tz in chrono_tz::TZ_VARIANTS {
        if tz.name().eq_ignore_ascii_case(trimmed) {
            return Ok(tz);
        }
    }
    Err(StorageError::TimeZoneNotFound(format!(
        "Unknown time zone: {trimmed}"
    )))
}

/// Computes the local day (`YYYY-MM-DD`) and next local midnight in UTC (matching `TemplateAssistantQuotaStore.Window()`).
pub fn quota_day_window(now_utc: DateTime<Utc>, tz: Tz) -> StorageResult<(String, DateTime<Utc>)> {
    let local = now_utc.with_timezone(&tz);
    let day_str = local.format("%Y-%m-%d").to_string();
    let tomorrow = local
        .date_naive()
        .succ_opt()
        .ok_or_else(|| StorageError::InvalidState("Date overflow computing next day".to_owned()))?;
    let midnight_naive = tomorrow
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| StorageError::InvalidState("Midnight construction failed".to_owned()))?;
    let reset_local = match tz.from_local_datetime(&midnight_naive) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(earliest, _) => earliest,
        chrono::LocalResult::None => {
            // In the rare event a timezone skips 00:00 (not Kyiv, which transitions at 03:00/04:00),
            // step forward one hour.
            let next_hour = tomorrow.and_hms_opt(1, 0, 0).ok_or_else(|| {
                StorageError::InvalidState("Fallback hour construction failed".to_owned())
            })?;
            tz.from_local_datetime(&next_hour)
                .earliest()
                .ok_or_else(|| {
                    StorageError::InvalidState("Could not resolve local midnight".to_owned())
                })?
        }
    };
    Ok((day_str, reset_local.with_timezone(&Utc)))
}

/// Strips legacy `" (без адреси)"` suffix identically to `DTEK.Shared.Scheduling.SubscriptionDisplayLabel`.
pub fn without_legacy_address_suffix(label: &str) -> String {
    const SUFFIX: &str = "(без адреси)";
    let trimmed = label.trim_end();
    if let Some(prefix) = trimmed.strip_suffix(SUFFIX) {
        return prefix.trim_end().to_owned();
    }
    // Case-insensitive Cyrillic check matching C# OrdinalIgnoreCase.
    let suffix_chars = SUFFIX.chars().count();
    let trimmed_chars = trimmed.chars().count();
    if trimmed_chars >= suffix_chars {
        let split_byte = trimmed
            .char_indices()
            .nth(trimmed_chars - suffix_chars)
            .map(|(idx, _)| idx);
        if let Some(byte_idx) = split_byte {
            if let (Some(head), Some(tail)) = (trimmed.get(..byte_idx), trimmed.get(byte_idx..)) {
                if tail.to_lowercase() == SUFFIX {
                    return head.trim_end().to_owned();
                }
            }
        }
    }
    label.to_owned()
}
