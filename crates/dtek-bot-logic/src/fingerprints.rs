//! Exact `.NET` `System.Text.Json` SHA-256 fingerprints matching live C# SQLite records.
//!
//! C#'s `JsonSerializer.Serialize` uses `JavaScriptEncoder.Default` which escapes non-ASCII
//! characters (such as Cyrillic street/city names) as uppercase `\uXXXX` and HTML-sensitive
//! characters (`"`, `&`, `'`, `+`, `<`, `>`, `` ` ``) as `\u00XX`. Matching that exact byte
//! representation ensures stored outbox rows, change-feed scopes, cutover proofs, and manage
//! callback fingerprints match C# byte-for-byte.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use crate::parsing::short_callback_hash;

/// Appends a JSON string literal escaped identically to `.NET` `JavaScriptEncoder.Default`.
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
                let mut utf16 = [0_u16; 2];
                for code_unit in c.encode_utf16(&mut utf16) {
                    let _ = write!(out, "\\u{code_unit:04X}");
                }
            }
        }
    }
    out.push('"');
}

/// Appends `"\"Key\":<val>"` with a nullable string value.
pub fn push_field_opt_str(out: &mut String, first: bool, key: &str, value: Option<&str>) {
    if !first {
        out.push(',');
    }
    out.push('"');
    out.push_str(key);
    out.push_str("\":");
    match value {
        Some(v) => push_dotnet_json_string(out, v),
        None => out.push_str("null"),
    }
}

/// Appends `"\"Key\":<val>"` with a non-null string value.
pub fn push_field_str(out: &mut String, first: bool, key: &str, value: &str) {
    push_field_opt_str(out, first, key, Some(value));
}

/// Appends `"\"Key\":<i64>"`.
pub fn push_field_i64(out: &mut String, first: bool, key: &str, value: i64) {
    if !first {
        out.push(',');
    }
    let _ = write!(out, "\"{key}\":{value}");
}

/// Appends `"\"Key\":<nullable i32>"`.
pub fn push_field_opt_i32(out: &mut String, first: bool, key: &str, value: Option<i32>) {
    if !first {
        out.push(',');
    }
    match value {
        Some(v) => {
            let _ = write!(out, "\"{key}\":{v}");
        }
        None => {
            let _ = write!(out, "\"{key}\":null");
        }
    }
}

/// Appends `"\"Key\":<bool>"`.
pub fn push_field_bool(out: &mut String, first: bool, key: &str, value: bool) {
    if !first {
        out.push(',');
    }
    let _ = write!(out, "\"{key}\":{}", if value { "true" } else { "false" });
}

/// Computes UPPERCASE SHA-256 hex matching C# `Convert.ToHexString(SHA256.HashData(...))`.
#[must_use]
pub fn sha256_upper(input: &[u8]) -> String {
    hex::encode_upper(Sha256::digest(input))
}

/// Computes lowercase SHA-256 hex matching C# `Convert.ToHexString(...).ToLowerInvariant()`.
#[must_use]
pub fn sha256_lower(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

/// Maps a region ID to its Data API `source_id` (`"kyiv"`/`"k"` -> `"dtek-kyiv"`, etc.).
#[must_use]
pub fn data_api_source_id_for_region(region_id: &str) -> Option<&'static str> {
    match region_id.trim().to_ascii_lowercase().as_str() {
        "kyiv" | "k" => Some("dtek-kyiv"),
        "kyiv_obl" => Some("dtek-kyiv-oblast"),
        "dnipro" => Some("dtek-dnipro"),
        "odesa" => Some("dtek-odesa"),
        "donetsk" => Some("dtek-donetsk"),
        _ => None,
    }
}

/// Normalizes settlement for Data API (`""` for Kyiv, `city` otherwise).
#[must_use]
pub fn data_api_settlement<'a>(region_id: &str, city: &'a str) -> &'a str {
    if data_api_source_id_for_region(region_id) == Some("dtek-kyiv") {
        ""
    } else {
        city
    }
}

/// Exact `HouseOutageTarget` UPPERCASE SHA-256 fingerprint (`HouseOutageNotifications.cs:17-22`).
#[must_use]
pub fn house_outage_target_fingerprint(
    owner_user_id: i64,
    channel_chat_id: &str,
    message_thread_id: Option<i32>,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
) -> String {
    let mut json = String::with_capacity(256);
    json.push('{');
    push_field_i64(&mut json, true, "OwnerUserId", owner_user_id);
    push_field_str(&mut json, false, "ChannelChatId", channel_chat_id);
    push_field_opt_i32(&mut json, false, "MessageThreadId", message_thread_id);
    push_field_str(&mut json, false, "RegionId", region_id);
    push_field_str(
        &mut json,
        false,
        "Settlement",
        data_api_settlement(region_id, city),
    );
    push_field_str(&mut json, false, "Street", street);
    push_field_str(&mut json, false, "House", house);
    json.push('}');
    sha256_upper(json.as_bytes())
}

/// Exact `InteractiveSyncTarget` UPPERCASE SHA-256 fingerprint (`InteractiveSync.cs:24-30`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# exact field order for byte-identical SHA-256 fingerprint compatibility"
)]
#[must_use]
pub fn interactive_sync_target_fingerprint(
    owner_user_id: i64,
    channel_chat_id: &str,
    message_thread_id: Option<i32>,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
    manual_group_key: Option<&str>,
    is_all_groups_subscription: bool,
    selected_line_id: &str,
) -> String {
    let mut json = String::with_capacity(320);
    json.push('{');
    push_field_i64(&mut json, true, "OwnerUserId", owner_user_id);
    push_field_str(&mut json, false, "ChannelChatId", channel_chat_id);
    push_field_opt_i32(&mut json, false, "MessageThreadId", message_thread_id);
    push_field_str(&mut json, false, "RegionId", region_id);
    push_field_str(&mut json, false, "City", city);
    push_field_str(&mut json, false, "Street", street);
    push_field_str(&mut json, false, "House", house);
    push_field_opt_str(&mut json, false, "ManualGroupKey", manual_group_key);
    push_field_bool(
        &mut json,
        false,
        "IsAllGroupsSubscription",
        is_all_groups_subscription,
    );
    push_field_str(&mut json, false, "SelectedLineId", selected_line_id);
    json.push('}');
    sha256_upper(json.as_bytes())
}

/// Exact `DataApiPublicationConfigurationFingerprint` lowercase SHA-256 (`DataApiRouting.cs:23-30`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# exact field order for byte-identical SHA-256 fingerprint compatibility"
)]
#[must_use]
pub fn data_api_publication_config_fingerprint(
    subscription_id: &str,
    owner_user_id: i64,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
    manual_group_key: Option<&str>,
    is_all_groups_subscription: bool,
) -> String {
    let manual_group = manual_group_key
        .map(|g| g.trim().to_ascii_uppercase())
        .unwrap_or_default();
    let mut json = String::with_capacity(320);
    json.push('{');
    push_field_str(&mut json, true, "SubscriptionId", subscription_id);
    push_field_i64(&mut json, false, "OwnerUserId", owner_user_id);
    push_field_opt_str(
        &mut json,
        false,
        "SourceId",
        data_api_source_id_for_region(region_id),
    );
    push_field_str(
        &mut json,
        false,
        "Settlement",
        data_api_settlement(region_id, city),
    );
    push_field_str(&mut json, false, "Street", street);
    push_field_str(&mut json, false, "House", house);
    push_field_str(&mut json, false, "ManualGroup", &manual_group);
    push_field_bool(
        &mut json,
        false,
        "IsAllGroupsSubscription",
        is_all_groups_subscription,
    );
    json.push('}');
    sha256_lower(json.as_bytes())
}

/// Exact `ChangeFeed` scope hash (`ChangeFeed.cs:36`: UPPERCASE SHA-256 of `"{bot}\n{connection_key}"`).
#[must_use]
pub fn change_feed_scope(bot_id: i64, connection_key: &str) -> String {
    sha256_upper(format!("{bot_id}\n{connection_key}").as_bytes())
}

/// Exact 16-char lowercase operator approval publication ID (`DtekDataApiOperatorApprovalCommand.cs:121`).
#[must_use]
pub fn operator_approval_publication_id(legacy_subscription_id: &str) -> String {
    let full = sha256_lower(legacy_subscription_id.as_bytes());
    full.chars().take(16).collect()
}

/// Computes the 12-char callback configuration fingerprint hash (`CallbackFreshness.cs:16-22`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# exact field order for byte-identical SHA-256 fingerprint compatibility"
)]
#[must_use]
pub fn manage_configuration_fingerprint(
    context: &str,
    subscription_id: &str,
    owner_user_id: i64,
    created_at_rfc3339: &str,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
    channel_chat_id: &str,
    message_thread_id: Option<i32>,
    is_all_groups_subscription: bool,
    manual_group_key: Option<&str>,
    selected_line_id: &str,
    enabled: bool,
    notify_on_schedule_changes: bool,
    notify_on_outage_info_changes: bool,
    delete_old_message_on_schedule_update: bool,
    reminder_minutes: i32,
    reminder_configured_at_rfc3339: Option<&str>,
    dtek_outage_emergency_only: bool,
    notify_on_restoration_time_changes: bool,
) -> String {
    let mut json = String::with_capacity(512);
    json.push('{');
    push_field_str(&mut json, true, "context", context);
    push_field_str(&mut json, false, "SubscriptionId", subscription_id);
    push_field_i64(&mut json, false, "OwnerUserId", owner_user_id);
    push_field_str(&mut json, false, "CreatedAtUtc", created_at_rfc3339);
    push_field_str(&mut json, false, "RegionId", region_id);
    push_field_str(&mut json, false, "City", city);
    push_field_str(&mut json, false, "Street", street);
    push_field_str(&mut json, false, "House", house);
    push_field_str(&mut json, false, "ChannelChatId", channel_chat_id);
    push_field_opt_i32(&mut json, false, "MessageThreadId", message_thread_id);
    push_field_bool(
        &mut json,
        false,
        "IsAllGroupsSubscription",
        is_all_groups_subscription,
    );
    push_field_opt_str(&mut json, false, "ManualGroupKey", manual_group_key);
    push_field_str(&mut json, false, "SelectedLineId", selected_line_id);
    push_field_bool(&mut json, false, "Enabled", enabled);
    push_field_bool(
        &mut json,
        false,
        "NotifyOnScheduleChanges",
        notify_on_schedule_changes,
    );
    push_field_bool(
        &mut json,
        false,
        "NotifyOnOutageInfoChanges",
        notify_on_outage_info_changes,
    );
    push_field_bool(
        &mut json,
        false,
        "DeleteOldMessageOnScheduleUpdate",
        delete_old_message_on_schedule_update,
    );
    push_field_i64(
        &mut json,
        false,
        "ReminderMinutes",
        i64::from(reminder_minutes),
    );
    push_field_opt_str(
        &mut json,
        false,
        "ReminderConfiguredAtUtc",
        reminder_configured_at_rfc3339,
    );
    push_field_bool(
        &mut json,
        false,
        "DtekOutageEmergencyOnly",
        dtek_outage_emergency_only,
    );
    push_field_bool(
        &mut json,
        false,
        "NotifyOnRestorationTimeChanges",
        notify_on_restoration_time_changes,
    );
    json.push('}');
    short_callback_hash(&json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotnet_json_string_escapes_cyrillic_and_html_like_system_text_json() {
        let mut out = String::new();
        push_dotnet_json_string(&mut out, "Київ & <1>");
        assert_eq!(out, r#""\u041A\u0438\u0457\u0432 \u0026 \u003C1\u003E""#);
    }

    #[test]
    fn fingerprints_have_expected_case_and_length() {
        let house =
            house_outage_target_fingerprint(42, "42", None, "kyiv", "Київ", "Хрещатик", "1");
        assert_eq!(house.len(), 64);
        assert!(house
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)));

        let cfg = data_api_publication_config_fingerprint(
            "S1",
            42,
            "kyiv",
            "Київ",
            "Хрещатик",
            "1",
            None,
            false,
        );
        assert_eq!(cfg.len(), 64);
        assert!(cfg
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));

        let pub_id = operator_approval_publication_id("S1");
        assert_eq!(pub_id.len(), 16);
    }
}
