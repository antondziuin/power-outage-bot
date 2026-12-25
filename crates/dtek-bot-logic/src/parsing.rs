//! Command routing parsers, callback payload parsers, regex matchers, HTML sanitization,
//! quiet hours, bot membership transitions, setup transition helpers, and history decisions.
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs`, `.QuietHours.cs`, `.BotMembership.cs`,
//! `SetupFlowTransitionHelper.cs`, and `SubscriptionHistoryNotificationHelper.cs`.

use std::sync::OnceLock;

use base64::Engine;
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use sha2::{Digest, Sha256};

// ── Main menu button labels ──────────────────────────────────────────────────

pub const MAIN_MENU_SCHEDULE_BUTTON: &str = "📅 Мій графік";
pub const MAIN_MENU_SCHEDULES_BUTTON: &str = "📅 Мої графіки";
pub const MAIN_MENU_ISSUES_BUTTON: &str = "⚠️ Потребують уваги";
pub const MAIN_MENU_NEW_BUTTON: &str = "➕ Додати графік";
pub const MAIN_MENU_MORE_BUTTON: &str = "☰ Ще";
pub const MAIN_MENU_SAVED_BUTTON: &str = "📍 Збережені адреси";
pub const MANAGE_CONFIGURE_BUTTON: &str = "⚙️ Налаштувати";
// Old reply keyboards remain on Telegram clients until the next menu is sent.
pub const MAIN_MENU_MANAGE_BUTTON: &str = "📋 Мої адреси";
pub const MAIN_MENU_CHANNELS_BUTTON: &str = "📣 Канали/групи";
pub const MAIN_MENU_ADD_BUTTON: &str = "➕ Додати адресу";
pub const MAIN_MENU_GROUP_BUTTON: &str = "🔢 Знаю свою групу";
pub const MAIN_MENU_ASSISTANT_BUTTON: &str = "🤖 GPT-помічник";
pub const MAIN_MENU_STATUS_BUTTON: &str = "📊 Статус";
pub const MAIN_MENU_CABINET_BUTTON: &str = "🔑 API та MQTT";
pub const MAIN_MENU_HELP_BUTTON: &str = "❓ Допомога";
pub const MAIN_MENU_SETTINGS_BUTTON: &str = "⚙️ Налаштування";
pub const MAIN_MENU_ADVANCED_ON_BUTTON: &str = "⚙️ Більше можливостей";
pub const MAIN_MENU_ADVANCED_OFF_BUTTON: &str = "◀️ Просте меню";
pub const MAIN_MENU_ADMIN_BUTTON: &str = "🛠 Адмінка";

pub const ASSISTANT_NEW_CHAT_BUTTON: &str = "🆕 Новий діалог";
pub const ASSISTANT_EXIT_BUTTON: &str = "🏠 Головне меню";

pub const ALL_GROUPS_SENTINEL: &str = "__ALL_GROUPS__";
pub const ALL_GROUPS_GROUP_TEXT: &str = "Всі групи регіону";
pub const MANAGE_SHOW_TODAY_BUTTON: &str = "📅 Розклад на сьогодні";
pub const MANAGE_SHOW_TOMORROW_BUTTON: &str = "📆 Розклад на завтра";
pub const MANAGE_SEND_TO_CHANNEL_BUTTON: &str = "📣 Відправити в канал/групу";

pub const SUPPORTED_INTENT_ROUTING_COMMANDS: &[&str] = &[
    "/schedule",
    "/add",
    "/setup",
    "/group",
    "/manage",
    "/settings",
    "/status",
    "/sync",
    "/help",
    "/cancel",
    "/edit",
    "/setgroup",
    "/menu_advanced_on",
    "/menu_advanced_off",
    "/admin",
    "/ask",
    "/none",
];

// ── Lazy compiled regexes (zero unwrap/expect/panic) ─────────────────────────

fn manual_group_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:(?:GPV)\s*)?(?P<major>\d+)\.(?P<minor>\d+)$").ok())
        .as_ref()
}

fn group_display_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:(?:ГРУПА|ЧЕРГА)\s*)?(?P<major>\d+)\.(?P<minor>\d+)$").ok()
    })
    .as_ref()
}

fn channel_link_code_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?P<digits>\d{6,10})$").ok())
        .as_ref()
}

fn channel_link_digits_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:/LINK(?:@\w+)?\s+)?(?P<digits>\d{6,10})$").ok())
        .as_ref()
}

fn outage_interval_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?P<start>\d{2}:\d{2})\s*-\s*(?P<end>\d{2}:\d{2})").ok())
        .as_ref()
}

fn outage_info_updated_suffix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\s*;\s*)?Оновлено:\s*\d{1,2}:\d{2}(?:\s+\d{1,2}\.\d{1,2}\.\d{2,4})?\s*$",
        )
        .ok()
    })
    .as_ref()
}

fn outage_info_status_prefix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:Діє\s+зараз|Активний\s+графік):\s*").ok())
        .as_ref()
}

fn house_like_input_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?P<house>\d{1,5}(?:\s*[/\-]\s*\d{1,5})?(?:\s*[A-Za-zА-Яа-яІіЇїЄєҐґ]{1,4})?)$",
        )
        .ok()
    })
    .as_ref()
}

fn city_prefix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:М\.?|МІСТО|С\.?|СЕЛО|СМТ\.?|СЕЛИЩЕ)\s+").ok())
        .as_ref()
}

fn street_prefix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:ВУЛ\.?|ВУЛИЦЯ|ПРОСП\.?|ПРОСПЕКТ|БУЛ\.?|БУЛЬВАР|ПРОВ\.?|ПРОВУЛОК|ПЛ\.?|ПЛОЩА|НАБ\.?|НАБЕРЕЖНА)\s+")
            .ok()
    })
    .as_ref()
}

fn house_prefix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:БУД\.?|БУДИНОК|ДІМ|ДОМ|#)\s*").ok())
        .as_ref()
}

fn cyrillic_letter_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[А-Яа-яІіЇїЄєҐґ]").ok())
        .as_ref()
}

fn assistant_all_tag_regex() -> Option<&'static FancyRegex> {
    static RE: OnceLock<Option<FancyRegex>> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?i)(?<!\w)@all(?!\w)").ok())
        .as_ref()
}

fn strict_gpv_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^GPV[1-9][0-9]*\.[1-9][0-9]*$").ok())
        .as_ref()
}

// ── Command parsing ──────────────────────────────────────────────────────────

/// Parses a slash command (`"/cmd@bot arg1 arg2"`) into `(lowercase_command, args)`.
#[must_use]
pub fn try_parse_command(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let (first_part, rest) = match trimmed.split_once(' ') {
        Some((head, tail)) => (head.trim(), tail.trim()),
        None => (trimmed, ""),
    };
    let command_raw = match first_part.find('@') {
        Some(idx) => &first_part[..idx],
        None => first_part,
    };
    Some((command_raw.to_lowercase(), rest.to_string()))
}

/// Resolves either a slash command or a main-menu reply-keyboard button into `(command, args)`.
#[must_use]
pub fn try_resolve_input_command(input: &str) -> Option<(String, String)> {
    if let Some(parsed) = try_parse_command(input) {
        return Some(parsed);
    }

    let normalized = input.trim();
    if normalized.is_empty() {
        return None;
    }

    let eq = |target: &str| normalized.to_lowercase() == target.to_lowercase();

    let cmd = if eq(MAIN_MENU_ADD_BUTTON) {
        "/setup"
    } else if eq(MAIN_MENU_NEW_BUTTON) {
        "/add"
    } else if eq(MAIN_MENU_GROUP_BUTTON) {
        "/group"
    } else if eq(MAIN_MENU_SCHEDULE_BUTTON) || eq(MAIN_MENU_SCHEDULES_BUTTON) {
        "/schedule"
    } else if eq(MAIN_MENU_ISSUES_BUTTON) {
        "/issues"
    } else if eq(MAIN_MENU_MORE_BUTTON) || eq(MAIN_MENU_SETTINGS_BUTTON) {
        "/settings"
    } else if eq(MAIN_MENU_MANAGE_BUTTON) || eq(MAIN_MENU_SAVED_BUTTON) || eq("📋 Адреси") {
        "/manage"
    } else if eq(MAIN_MENU_CHANNELS_BUTTON) || eq("📣 Мої канали/групи") {
        "/channels"
    } else if eq(MAIN_MENU_STATUS_BUTTON) {
        "/status"
    } else if eq(MAIN_MENU_CABINET_BUTTON) {
        "/api"
    } else if eq(MAIN_MENU_HELP_BUTTON) {
        "/help"
    } else if eq(MAIN_MENU_ASSISTANT_BUTTON) {
        "/ask"
    } else if eq(MAIN_MENU_ADVANCED_ON_BUTTON) {
        "/menu_advanced_on"
    } else if eq(MAIN_MENU_ADVANCED_OFF_BUTTON) {
        "/menu_advanced_off"
    } else if eq(MAIN_MENU_ADMIN_BUTTON) {
        "/admin"
    } else {
        return None;
    };

    Some((cmd.to_string(), String::new()))
}

// ── Callback parsing ─────────────────────────────────────────────────────────

/// Parses a `setup:<action>:<payload>` callback data string.
#[must_use]
pub fn try_parse_setup_callback_data(data: Option<&str>) -> Option<(String, String)> {
    let raw = data?.trim();
    let mut parts = raw.splitn(3, ':');
    let prefix = parts.next()?.trim();
    let action_raw = parts.next()?.trim();
    let payload_raw = parts.next()?.trim();
    if !prefix.eq_ignore_ascii_case("setup") || payload_raw.is_empty() {
        return None;
    }
    let action = action_raw.to_ascii_lowercase();
    match action.as_str() {
        "region" | "city" | "street" | "house" | "house_page" | "confirm" | "channel"
        | "cancel" | "noop" | "back" | "mode" | "group" | "group_confirm" | "group_pick"
        | "fallback" => Some((action, payload_raw.to_string())),
        _ => None,
    }
}

/// Parses a `manage:<action>:<payload>` callback data string, expanding short action aliases.
#[must_use]
pub fn try_parse_manage_callback_data(data: Option<&str>) -> Option<(String, String)> {
    let raw = data?.trim();
    let mut parts = raw.splitn(3, ':');
    let prefix = parts.next()?.trim();
    let action_raw = parts.next()?.trim();
    let payload_raw = parts.next()?.trim();
    if !prefix.eq_ignore_ascii_case("manage") || payload_raw.is_empty() {
        return None;
    }
    let lowered = action_raw.to_ascii_lowercase();
    let expanded = match lowered.as_str() {
        "e" => "toggle",
        "ns" => "notify_schedule",
        "no" => "notify_outage",
        "rc" => "reminder_minutes",
        "de" => "dtek_emergency_only",
        "re" => "notify_restoration",
        "es" => "emergency_sound",
        "do" => "delete_old_on_update",
        "x" => "delete_ok",
        "ga" => "group_auto",
        "gp" => "group_pick",
        "at" => "appearance_toggle",
        "ap" => "appearance_preset",
        "aw" => "appearance_webapp",
        other => other,
    };
    match expanded {
        "add"
        | "new"
        | "help"
        | "move"
        | "known_group"
        | "emergency_sound"
        | "menu"
        | "settings"
        | "advanced"
        | "details"
        | "list"
        | "open"
        | "service"
        | "toggle"
        | "sync"
        | "schedules"
        | "schedule"
        | "issues"
        | "show_day"
        | "send_day"
        | "edit"
        | "group_help"
        | "group_auto"
        | "group_change"
        | "group_pick"
        | "history"
        | "notify_schedule"
        | "notify_outage"
        | "reminder_minutes"
        | "dtek_emergency_only"
        | "notify_restoration"
        | "delete_old_on_update"
        | "delete"
        | "delete_ok"
        | "rephoto_sub"
        | "appearance"
        | "appearance_toggle"
        | "appearance_preset"
        | "appearance_webapp"
        | "noop" => Some((expanded.to_string(), payload_raw.to_string())),
        _ => None,
    }
}

/// Parses an `admin:<action>:<payload>` callback data string.
#[must_use]
pub fn try_parse_admin_callback_data(data: Option<&str>) -> Option<(String, String)> {
    let raw = data?.trim();
    let mut parts = raw.splitn(3, ':');
    let prefix = parts.next()?.trim();
    let action_raw = parts.next()?.trim();
    let payload_raw = parts.next()?.trim();
    if !prefix.eq_ignore_ascii_case("admin") || payload_raw.is_empty() {
        return None;
    }
    let action = action_raw.to_ascii_lowercase();
    match action.as_str() {
        "users" | "open" | "uaddrs" | "utoggle" | "rsubs" | "rrefresh" | "rrun" | "rc"
        | "rjson" | "rjc" | "metrics" | "md" | "bcast" | "bsend" | "bcancel" | "menu" | "noop"
        | "rephoto" | "designs" | "design" | "dimg" | "dhtml" => {
            Some((action, payload_raw.to_string()))
        }
        _ => None,
    }
}

/// Computes the 9-byte base64url (unpadded, 12-char) SHA-256 hash used in callback payloads.
#[must_use]
pub fn short_callback_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let prefix = digest.get(..9).unwrap_or(digest.as_slice());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(prefix)
}

/// Compacts a subscription ID into `<= 13` bytes (`id` if short, `"~<hash>"` otherwise).
#[must_use]
pub fn compact_manage_selector(id: &str) -> String {
    if id.len() <= 13 {
        id.to_string()
    } else {
        format!("~{}", short_callback_hash(id))
    }
}

/// Builds `"<compact_selector>|<page>"` payload for manage navigation callbacks.
#[must_use]
pub fn build_manage_target_payload(key_or_selector: &str, return_list_page: i32) -> String {
    let normalized = key_or_selector.trim();
    if normalized.is_empty() {
        return String::new();
    }
    format!(
        "{}|{}",
        compact_manage_selector(normalized),
        return_list_page.max(0)
    )
}

/// Parses `"<selector>[|<page>]"` into `(selector, page)`.
#[must_use]
pub fn try_parse_manage_target_payload(payload: &str) -> Option<(String, i32)> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.splitn(2, '|');
    let key = parts.next()?.trim();
    if key.is_empty() {
        return None;
    }
    let page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    Some((key.to_string(), page))
}

/// Parses `"<selector>|<today|tomorrow>[|<page>]"` into `(selector, day_selector, page)`.
#[must_use]
pub fn try_parse_manage_show_day_payload(payload: &str) -> Option<(String, String, i32)> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.splitn(3, '|');
    let selector = parts.next()?.trim();
    let day = parts.next()?.trim().to_ascii_lowercase();
    if selector.is_empty() || (day != "today" && day != "tomorrow") {
        return None;
    }
    let page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    Some((selector.to_string(), day, page))
}

/// Parses `"<selector>|<group>[|<page>]"` for manage group picker callbacks.
/// The caller checks the queue format against the selected subscription's region.
#[must_use]
pub fn try_parse_manage_group_pick_payload(payload: &str) -> Option<(String, String, i32)> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.splitn(3, '|');
    let selector = parts.next()?.trim();
    let group_raw = parts.next()?.trim();
    if selector.is_empty() || group_raw.is_empty() {
        return None;
    }
    let group = if dtek_core::regions::is_whole_queue(group_raw) {
        group_raw.to_string()
    } else {
        try_normalize_manual_group_key(group_raw)?
    };
    let page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    Some((selector.to_string(), group, page))
}

/// Parses `"<target_user_id>[|<return_users_page>]"`.
#[must_use]
pub fn try_parse_admin_open_payload(payload: &str) -> Option<(i64, i32)> {
    let trimmed = payload.trim();
    let mut parts = trimmed.splitn(2, '|');
    let target_user_id = parts.next()?.trim().parse::<i64>().ok()?;
    if target_user_id == 0 {
        return None;
    }
    let page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    Some((target_user_id, page))
}

/// Parses `"<target_user_id>[|<addresses_page>[|<return_users_page>]]"`.
#[must_use]
pub fn try_parse_admin_addresses_payload(payload: &str) -> Option<(i64, i32, i32)> {
    let trimmed = payload.trim();
    let mut parts = trimmed.splitn(3, '|');
    let target_user_id = parts.next()?.trim().parse::<i64>().ok()?;
    if target_user_id == 0 {
        return None;
    }
    let addresses_page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    let return_users_page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    Some((target_user_id, addresses_page, return_users_page))
}

/// Parses `"<subscription_id>|<target_user_id>[|<addresses_page>[|<return_users_page>]]"`.
#[must_use]
pub fn try_parse_admin_user_toggle_payload(payload: &str) -> Option<(String, i64, i32, i32)> {
    let trimmed = payload.trim();
    let mut parts = trimmed.splitn(4, '|');
    let subscription_id = parts.next()?.trim();
    let target_user_id = parts.next()?.trim().parse::<i64>().ok()?;
    if subscription_id.is_empty() || target_user_id == 0 {
        return None;
    }
    let addresses_page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    let return_users_page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    Some((
        subscription_id.to_string(),
        target_user_id,
        addresses_page,
        return_users_page,
    ))
}

/// Validates and strips the `|r<revision>` suffix from a setup callback payload.
#[must_use]
pub fn try_read_current_setup_view_payload(
    setup_view_revision: i64,
    payload: &str,
) -> Option<String> {
    let Some(marker) = payload.rfind("|r") else {
        return (setup_view_revision == 0).then(|| payload.to_string());
    };
    let rev_str = &payload[marker + 2..];
    if !rev_str.bytes().all(|b| b.is_ascii_digit()) || rev_str.is_empty() {
        return None;
    }
    let revision = rev_str.parse::<i64>().ok()?;
    if revision <= 0 || revision != setup_view_revision {
        return None;
    }
    let value = &payload[..marker];
    if value.is_empty() {
        return None;
    }
    Some(value.to_string())
}

// ── Group, Channel Link, Address & Text helpers ──────────────────────────────

/// Only Chernivtsi publishes whole queues. A bare number elsewhere remains a search prefix.
#[must_use]
pub fn normalize_region_group(region: &str, input: &str) -> Option<String> {
    if !region.eq_ignore_ascii_case("chernivtsi") {
        return try_normalize_manual_group_key(input);
    }
    let upper = input.trim().to_uppercase();
    let number = ["GPV", "ГРУПА", "ЧЕРГА"]
        .iter()
        .find_map(|prefix| upper.strip_prefix(prefix))
        .unwrap_or(&upper)
        .trim();
    let key = format!("GPV{number}");
    dtek_core::regions::is_whole_queue(&key).then_some(key)
}

/// Normalizes a manual group input (`"3.2"`, `"GPV 3.2"`, `"Група 3.2"`, `"Черга 3.2"`) to `"GPV3.2"`.
#[must_use]
pub fn try_normalize_manual_group_key(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(caps) = manual_group_regex().and_then(|re| re.captures(trimmed)) {
        if let (Some(major), Some(minor)) = (caps.name("major"), caps.name("minor")) {
            return Some(format!("GPV{}.{}", major.as_str(), minor.as_str()));
        }
    }
    if let Some(caps) = group_display_regex().and_then(|re| re.captures(trimmed)) {
        if let (Some(major), Some(minor)) = (caps.name("major"), caps.name("minor")) {
            return Some(format!("GPV{}.{}", major.as_str(), minor.as_str()));
        }
    }
    None
}

/// Returns `true` if `value` matches `\AGPV[1-9][0-9]*\.[1-9][0-9]*\z`.
#[must_use]
pub fn is_strict_gpv_key(value: &str) -> bool {
    strict_gpv_regex().is_some_and(|re| re.is_match(value))
}

/// Extracts a 6–10 digit channel link code from `"123456"` or `"/link@bot 123456"`.
#[must_use]
pub fn try_extract_channel_link_code(input: Option<&str>) -> Option<String> {
    let trimmed = input?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(caps) = channel_link_code_regex().and_then(|re| re.captures(trimmed)) {
        if let Some(digits) = caps.name("digits") {
            return Some(digits.as_str().to_string());
        }
    }
    if let Some(caps) = channel_link_digits_regex().and_then(|re| re.captures(trimmed)) {
        if let Some(digits) = caps.name("digits") {
            return Some(digits.as_str().to_string());
        }
    }
    None
}

/// Builds deduplicated Telegram chat lookup candidates for raw user input (e.g. `"12345"` -> `["12345", "-10012345", "-12345"]`).
#[must_use]
pub fn build_chat_lookup_candidates(raw_input: &str) -> Vec<String> {
    let input = raw_input.trim();
    if input.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut push_unique = |val: String| {
        if !val.is_empty()
            && !candidates
                .iter()
                .any(|c: &String| c.eq_ignore_ascii_case(&val))
        {
            candidates.push(val);
        }
    };
    push_unique(input.to_string());
    if let Ok(num) = input.parse::<i64>() {
        if num > 0 {
            push_unique(format!("-100{num}"));
            push_unique(format!("-{num}"));
        }
    }
    candidates
}

/// Escapes `&`, `<`, and `>` for Telegram `parse_mode=HTML`.
#[must_use]
pub fn sanitize_for_telegram_html(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Sanitizes an arbitrary filename segment (ASCII letters, digits, `-`, `_`, `.`).
#[must_use]
pub fn sanitize_file_name_part(value: Option<&str>, max_length: usize) -> String {
    let Some(raw) = value else {
        return "item".to_string();
    };
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= max_length {
            break;
        }
    }
    let trimmed = out.trim_matches(['_', '.']);
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Builds the PNG attachment filename (`"schedule_<group>_<epoch>.png"`).
#[must_use]
pub fn build_png_file_name(group_key: &str, day_epoch: i64) -> String {
    let safe_group = sanitize_file_name_part(Some(group_key), 32);
    format!("schedule_{safe_group}_{day_epoch}.png")
}

/// Strips `"Діє зараз: "` / `"Активний графік: "` status prefixes from outage info text.
#[must_use]
pub fn strip_outage_info_status_prefix(text: &str) -> String {
    match outage_info_status_prefix_regex() {
        Some(re) => re.replace(text.trim(), "").trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Strips trailing `"Оновлено: HH:MM dd.MM.yyyy"` suffix from outage info text.
#[must_use]
pub fn strip_outage_info_updated_suffix(text: &str) -> String {
    match outage_info_updated_suffix_regex() {
        Some(re) => re.replace(text.trim(), "").trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Extracts `(start, end)` intervals like `"09:00 - 12:30"` from outage text.
#[must_use]
pub fn extract_outage_intervals(text: &str) -> Vec<(String, String)> {
    let Some(re) = outage_interval_regex() else {
        return Vec::new();
    };
    re.captures_iter(text)
        .filter_map(|caps| {
            Some((
                caps.name("start")?.as_str().to_string(),
                caps.name("end")?.as_str().to_string(),
            ))
        })
        .collect()
}

/// Strips Ukrainian city/street/house prefixes (`"м. "`, `"вул. "`, `"буд. "`) for search.
#[must_use]
pub fn strip_city_prefix(value: &str) -> String {
    match city_prefix_regex() {
        Some(re) => re.replace(value.trim(), "").trim().to_string(),
        None => value.trim().to_string(),
    }
}

/// Strips Ukrainian street type prefixes (`"вул. "`, `"просп. "`, etc.).
#[must_use]
pub fn strip_street_prefix(value: &str) -> String {
    match street_prefix_regex() {
        Some(re) => re.replace(value.trim(), "").trim().to_string(),
        None => value.trim().to_string(),
    }
}

/// Strips Ukrainian house prefixes (`"буд. "`, `"#"`, etc.).
#[must_use]
pub fn strip_house_prefix(value: &str) -> String {
    match house_prefix_regex() {
        Some(re) => re.replace(value.trim(), "").trim().to_string(),
        None => value.trim().to_string(),
    }
}

/// Returns `true` when `value` looks like a house number (`"12"`, `"12/4"`, `"12А"`).
#[must_use]
pub fn is_house_like_input(value: &str) -> bool {
    house_like_input_regex().is_some_and(|re| re.is_match(value.trim()))
}

/// Returns `true` when `value` contains at least one Cyrillic letter (including Ukrainian `ІіЇїЄєҐґ`).
#[must_use]
pub fn contains_cyrillic(value: &str) -> bool {
    cyrillic_letter_regex().is_some_and(|re| re.is_match(value))
}

/// Extracts the admin `@all` scope tag from an assistant question (`(cleaned_question, include_all)`).
#[must_use]
pub fn extract_assistant_question_scope(question: &str) -> (String, bool) {
    let Some(re) = assistant_all_tag_regex() else {
        return (question.trim().to_string(), false);
    };
    let has_tag = re.is_match(question).unwrap_or(false);
    if !has_tag {
        return (question.trim().to_string(), false);
    }
    let cleaned = re.replace_all(question, " ");
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (collapsed, true)
}

/// Builds a stable, safe update-kind token (`<= 32` ASCII `[a-z0-9/_-]`, or `"none"` if empty).
#[must_use]
pub fn kind_token(value: Option<&str>, separator: char) -> String {
    let raw = value.unwrap_or("");
    let head = match raw.find(separator) {
        Some(idx) => &raw[..idx],
        None => raw,
    };
    let token: String = head
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '_' | '-'))
        .take(32)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if token.is_empty() {
        "none".to_string()
    } else {
        token
    }
}

// ── Quiet Hours ──────────────────────────────────────────────────────────────

/// Whole-hour quiet window check in Kyiv time (`end` is exclusive; supports overnight e.g. 22..7).
#[must_use]
pub fn is_within_quiet_hours(hour: u32, start: i32, end: i32) -> bool {
    if hour >= 24 || !(dtek_core::models::QuietHoursRange { start, end }).is_valid() {
        return false;
    }
    let h = hour as i32;
    if start < end {
        h >= start && h < end
    } else {
        h >= start || h < end
    }
}

// ── Bot Membership ───────────────────────────────────────────────────────────

/// Interprets a `my_chat_member` update for a private chat into `(user_id, blocked)`.
///
/// Only `member -> kicked` (blocked = true) and `kicked -> member` (blocked = false)
/// for the bot's own user ID produce a transition.
#[must_use]
pub fn try_read_private_bot_membership(
    chat_id: i64,
    chat_type: &str,
    bot_id: Option<i64>,
    old_member_user_id: Option<i64>,
    old_status: Option<&str>,
    new_member_user_id: Option<i64>,
    new_status: Option<&str>,
) -> Option<(i64, bool)> {
    let expected_bot_id = bot_id.filter(|&id| id > 0)?;
    if chat_id <= 0 || !chat_type.eq_ignore_ascii_case("private") {
        return None;
    }
    if old_member_user_id != Some(expected_bot_id) || new_member_user_id != Some(expected_bot_id) {
        return None;
    }
    let old = old_status?;
    let new = new_status?;
    if old == new {
        return None;
    }
    if new == "kicked" && old == "member" {
        Some((chat_id, true))
    } else if old == "kicked" && new == "member" {
        Some((chat_id, false))
    } else {
        None
    }
}

// ── SubscriptionHistoryNotificationHelper ────────────────────────────────────

/// Decision matrix for schedule/outage change notifications and daily change history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryNotificationDecision {
    pub notify_schedule: bool,
    pub notify_outage_info: bool,
    pub should_append_history: bool,
    pub group_changed_for_history: bool,
    pub schedule_changed_for_history: bool,
    pub outage_info_changed_for_history: bool,
}

/// Resolves notification and history append flags from change signals and subscription settings.
#[must_use]
pub fn resolve_history_notification_decision(
    group_changed: bool,
    schedule_slots_changed: bool,
    outage_info_changed: bool,
    notify_on_schedule_changes: bool,
    notify_on_outage_info_changes: bool,
) -> HistoryNotificationDecision {
    let notify_schedule = schedule_slots_changed && notify_on_schedule_changes;
    let notify_outage_info = outage_info_changed && notify_on_outage_info_changes;
    let group_changed_for_history = group_changed && notify_on_schedule_changes;
    let schedule_changed_for_history = schedule_slots_changed && notify_on_schedule_changes;
    let should_append_history =
        group_changed_for_history || schedule_changed_for_history || notify_outage_info;

    HistoryNotificationDecision {
        notify_schedule,
        notify_outage_info,
        should_append_history,
        group_changed_for_history,
        schedule_changed_for_history,
        outage_info_changed_for_history: notify_outage_info,
    }
}

// ── SetupFlowTransitionHelper ────────────────────────────────────────────────

/// Returns `true` if finishing an address edit should update an existing subscription.
#[must_use]
pub fn should_apply_edited_address(editing_subscription_id: Option<&str>) -> bool {
    editing_subscription_id.is_some_and(|id| !id.trim().is_empty())
}

/// Returns `true` if stepping back from `AwaitChannel` should go to group-only selection.
#[must_use]
pub fn should_return_to_group_only_from_channel(
    setup_manual_group_key: Option<&str>,
    street: Option<&str>,
    house: Option<&str>,
) -> bool {
    setup_manual_group_key.is_some_and(|v| !v.trim().is_empty())
        && street.is_none_or(|v| v.trim().is_empty())
        && house.is_none_or(|v| v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_static_regexes_compile() {
        assert!(manual_group_regex().is_some());
        assert!(group_display_regex().is_some());
        assert!(channel_link_code_regex().is_some());
        assert!(channel_link_digits_regex().is_some());
        assert!(outage_interval_regex().is_some());
        assert!(outage_info_updated_suffix_regex().is_some());
        assert!(outage_info_status_prefix_regex().is_some());
        assert!(house_like_input_regex().is_some());
        assert!(city_prefix_regex().is_some());
        assert!(street_prefix_regex().is_some());
        assert!(house_prefix_regex().is_some());
        assert!(cyrillic_letter_regex().is_some());
        assert!(assistant_all_tag_regex().is_some());
        assert!(strict_gpv_regex().is_some());
    }

    #[test]
    fn parses_slash_and_button_commands() {
        assert_eq!(
            try_parse_command("/Start@my_dtek_bot hello world"),
            Some(("/start".into(), "hello world".into()))
        );
        assert_eq!(
            try_resolve_input_command("📋 Мої адреси"),
            Some(("/manage".into(), String::new()))
        );
        assert_eq!(
            try_resolve_input_command("📣 Мої канали/групи"),
            Some(("/channels".into(), String::new()))
        );
        assert_eq!(try_resolve_input_command("привіт"), None);
    }

    #[test]
    fn parses_manage_aliases_and_setup_revision() {
        assert_eq!(
            try_parse_manage_callback_data(Some("manage:ns:S123|0|1|abcd")),
            Some(("notify_schedule".into(), "S123|0|1|abcd".into()))
        );
        assert_eq!(
            try_parse_manage_callback_data(Some("manage:rc:S123|0|15|abcd")),
            Some(("reminder_minutes".into(), "S123|0|15|abcd".into()))
        );
        assert_eq!(
            try_read_current_setup_view_payload(3, "kyiv|r3"),
            Some("kyiv".into())
        );
        assert_eq!(try_read_current_setup_view_payload(3, "kyiv|r2"), None);
        assert_eq!(
            try_read_current_setup_view_payload(0, "kyiv"),
            Some("kyiv".into())
        );
    }

    #[test]
    fn normalizes_groups_and_link_codes() {
        assert_eq!(
            try_normalize_manual_group_key("gpv 4.2"),
            Some("GPV4.2".into())
        );
        assert_eq!(
            try_normalize_manual_group_key("Черга 1.1"),
            Some("GPV1.1".into())
        );
        for input in ["12", "GPV12", "Черга 12"] {
            assert_eq!(
                normalize_region_group("chernivtsi", input).as_deref(),
                Some("GPV12")
            );
            assert!(normalize_region_group("lviv", input).is_none());
        }
        for input in ["0", "13", "01", "1.2", "GPV"] {
            assert!(normalize_region_group("chernivtsi", input).is_none());
        }
        assert!(is_strict_gpv_key("GPV12.3"));
        assert!(!is_strict_gpv_key("GPV0.1"));
        assert_eq!(
            try_extract_channel_link_code(Some("/link@bot 654321")),
            Some("654321".into())
        );
        assert_eq!(try_extract_channel_link_code(Some("12345")), None);
    }

    #[test]
    fn assistant_all_tag_handles_word_boundaries() {
        let (q, all) = extract_assistant_question_scope("@all який статус?");
        assert!(all);
        assert_eq!(q, "який статус?");

        let (q2, all2) = extract_assistant_question_scope("email@all.com статус");
        assert!(!all2);
        assert_eq!(q2, "email@all.com статус");
    }

    #[test]
    fn quiet_hours_handles_same_day_and_midnight_wrap() {
        assert!(is_within_quiet_hours(23, 22, 7));
        assert!(is_within_quiet_hours(0, 22, 7));
        assert!(is_within_quiet_hours(6, 22, 7));
        assert!(!is_within_quiet_hours(7, 22, 7));
        assert!(!is_within_quiet_hours(21, 22, 7));
        assert!(!is_within_quiet_hours(12, 10, 10));
        assert!(is_within_quiet_hours(10, 10, 14));
        assert!(!is_within_quiet_hours(14, 10, 14));
        assert!(!is_within_quiet_hours(12, -1, 14));
        assert!(!is_within_quiet_hours(23, 22, 24));
        assert!(!is_within_quiet_hours(24, 22, 7));
    }

    #[test]
    fn membership_transitions_match_csharp() {
        assert_eq!(
            try_read_private_bot_membership(
                42,
                "private",
                Some(999),
                Some(999),
                Some("member"),
                Some(999),
                Some("kicked")
            ),
            Some((42, true))
        );
        assert_eq!(
            try_read_private_bot_membership(
                42,
                "private",
                Some(999),
                Some(999),
                Some("kicked"),
                Some(999),
                Some("member")
            ),
            Some((42, false))
        );
        assert_eq!(
            try_read_private_bot_membership(
                42,
                "group",
                Some(999),
                Some(999),
                Some("member"),
                Some(999),
                Some("kicked")
            ),
            None
        );
    }

    #[test]
    fn history_notification_decision_matches_helper() {
        let d = resolve_history_notification_decision(true, false, true, false, true);
        assert!(!d.notify_schedule);
        assert!(d.notify_outage_info);
        assert!(d.should_append_history);
        assert!(!d.group_changed_for_history);
        assert!(d.outage_info_changed_for_history);
    }
}
