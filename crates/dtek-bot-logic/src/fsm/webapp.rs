//! WebApp inbox processor, signed launch validation, receipt deduplication,
//! setup/settings/post-appearance WebApp data handlers, and poll-timeout helper.
//!
//! Ported from `WebAppSubmissions.cs`, `WebAppPreferences.cs`, `WebAppSelection.cs`,
//! `UpdateCommandRouting.cs`, and `HostedService.cs` (`HandleSetupWebAppDataAsync`,
//! `TryParseWebAppAddressPayload`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Serialize;
use serde_json::{Map, Value};

use dtek_core::auth::{TelegramWebAppLaunchIdentity, TelegramWebAppLaunchToken};
use dtek_core::models::{
    ChannelSubscriptionState, SetupSessionState, SetupStep, SetupWebAppPreferences,
    SubscriptionWebAppPreferences, WebAppSubmissionReceipt,
};
use dtek_core::regions::is_oe_region;

use crate::error::BotResult;
use crate::fingerprints::sha256_upper;
use crate::fsm::helpers::{
    is_delete_message_successful, is_setup_web_app_enabled, requires_city, retire_inline_controls,
    save_state_snapshot, send_navigation_failure, send_private_text_safe,
    supports_dtek_house_outage_notifications, supports_schedule_reminders,
    try_delete_message_silently, try_read_json_bool, try_read_json_str, try_resolve_region,
    uses_data_api, EXPIRED_TEMPLATE_EDITOR_NOTICE, OBSOLETE_WEBAPP_FORM_NOTICE,
    TEMPLATE_EDITOR_SUBMISSION_SCOPE,
};
use crate::fsm::navigation::{explain_group_only_selection_during_address_edit, send_main_menu};
use crate::fsm::post_appearance::{
    handle_post_appearance_webapp_data, has_post_appearance_changed,
    normalize_post_appearance_settings, post_appearance_launch_fingerprint,
    try_parse_post_appearance_webapp_data, PostAppearanceWebAppUpdate,
};
use crate::fsm::setup_wizard::{
    apply_edited_address, complete_address_setup, move_to_await_channel_step,
    try_complete_private_setup,
};
use crate::fsm::template_editor::{
    apply_queued_template_editor, queue_template_refresh, validate_template_editor_submission,
};
use crate::parsing::{sanitize_for_telegram_html, try_normalize_manual_group_key};
use crate::ports::{BotPorts, BotRuntimeConfig, SendLane, WebAppSubmissionRow};
use crate::state::BotRuntimeState;

const WEBAPP_SUBMISSIONS_BATCH_LIMIT: usize = 20;
const WEBAPP_RETRY_PRUNE_MINUTES: i64 = 30;
const SETUP_WEBAPP_CLOCK_SKEW_SECONDS: i64 = 30;

/// Parsed payload from the setup address/group selection WebApp (`SetupWebAppAddressPayload`).
#[derive(Debug, Clone, Default)]
pub struct SetupWebAppAddressPayload {
    pub kind: String,
    pub region_id: String,
    pub city: Option<String>,
    pub street: String,
    pub house: String,
    pub group_key: Option<String>,
    pub group_selection_mode: Option<String>,
    pub line_id: Option<String>,
    pub line_label: Option<String>,
    pub address_confirmed: bool,
    pub group_confirmed: bool,
    pub preferences: Option<SetupWebAppPreferences>,
}

// ── Strict JSON Parser Rejecting Duplicate Keys & Deep Nesting ───────────────

/// Maximum JSON container nesting depth permitted for WebApp payloads (matches C# `MaxDepth = 12`).
pub(crate) const WEBAPP_JSON_MAX_DEPTH: usize = 12;

/// Parses `raw` into a `serde_json::Value` while enforcing [`WEBAPP_JSON_MAX_DEPTH`] and
/// rejecting duplicate keys in any JSON object (ordinal comparison, matching C#
/// `HasUniqueJsonProperties` + `JsonDocumentOptions { MaxDepth = 12 }`).
pub(crate) fn parse_json_unique_keys(raw: &str) -> Result<Value, String> {
    parse_json_unique_keys_with_max_depth(raw, WEBAPP_JSON_MAX_DEPTH)
}

fn parse_json_unique_keys_with_max_depth(raw: &str, max_depth: usize) -> Result<Value, String> {
    struct UniqueValue {
        depth: usize,
        max_depth: usize,
    }

    impl<'de> de::DeserializeSeed<'de> for UniqueValue {
        type Value = Value;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(UniqueVisitor {
                depth: self.depth,
                max_depth: self.max_depth,
            })
        }
    }

    struct UniqueVisitor {
        depth: usize,
        max_depth: usize,
    }

    impl<'de> Visitor<'de> for UniqueVisitor {
        type Value = Value;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON value with unique object keys")
        }

        fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
            Ok(Value::Bool(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
            Ok(Value::Number(v.into()))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
            Ok(Value::Number(v.into()))
        }

        fn visit_f64<E>(self, v: f64) -> Result<Value, E>
        where
            E: de::Error,
        {
            serde_json::Number::from_f64(v)
                .map(Value::Number)
                .ok_or_else(|| de::Error::custom("non-finite JSON number"))
        }

        fn visit_str<E>(self, v: &str) -> Result<Value, E> {
            Ok(Value::String(v.to_string()))
        }

        fn visit_string<E>(self, v: String) -> Result<Value, E> {
            Ok(Value::String(v))
        }

        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }

        fn visit_none<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let next_depth = self.depth.saturating_add(1);
            if next_depth > self.max_depth {
                return Err(de::Error::custom("maximum JSON depth exceeded"));
            }
            let mut items = Vec::new();
            while let Some(item) = seq.next_element_seed(UniqueValue {
                depth: next_depth,
                max_depth: self.max_depth,
            })? {
                items.push(item);
            }
            Ok(Value::Array(items))
        }

        fn visit_map<A>(self, mut map: A) -> Result<Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let next_depth = self.depth.saturating_add(1);
            if next_depth > self.max_depth {
                return Err(de::Error::custom("maximum JSON depth exceeded"));
            }
            let mut out = Map::new();
            let mut seen = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) {
                    return Err(de::Error::custom("duplicate JSON property"));
                }
                let val = map.next_value_seed(UniqueValue {
                    depth: next_depth,
                    max_depth: self.max_depth,
                })?;
                out.insert(key, val);
            }
            Ok(Value::Object(out))
        }
    }

    let mut de = serde_json::Deserializer::from_str(raw);
    let val = de
        .deserialize_any(UniqueVisitor {
            depth: 0,
            max_depth,
        })
        .map_err(|e| e.to_string())?;
    de.end().map_err(|e| e.to_string())?;
    Ok(val)
}

fn try_read_required_bool(obj: &Value, name: &str) -> Option<bool> {
    obj.get(name).and_then(Value::as_bool)
}

fn try_read_reminder_minutes(obj: &Value) -> Option<i32> {
    let val = obj.get("reminderMinutes")?.as_i64()?;
    let mins = i32::try_from(val).ok()?;
    matches!(mins, 0 | 15 | 30).then_some(mins)
}

fn try_read_setup_preferences(root: &Value) -> Result<Option<SetupWebAppPreferences>, ()> {
    let Some(value) = root.get("setupPreferences") else {
        return Ok(None);
    };
    if !value.is_object() {
        return Err(());
    }
    let destination = match try_read_json_str(value, "destination").as_deref() {
        Some("private") => "private".to_string(),
        Some("chat") => "chat".to_string(),
        _ => return Err(()),
    };
    let Some(schedule) = try_read_required_bool(value, "notifyOnScheduleChanges") else {
        return Err(());
    };
    let Some(outages) = try_read_required_bool(value, "notifyOnOutageInfoChanges") else {
        return Err(());
    };
    let Some(delete_old) = try_read_required_bool(value, "deleteOldMessageOnScheduleUpdate") else {
        return Err(());
    };
    let Some(reminder) = try_read_reminder_minutes(value) else {
        return Err(());
    };

    let emergency_only = if value.get("dtekOutageEmergencyOnly").is_some() {
        let Some(chosen) = try_read_required_bool(value, "dtekOutageEmergencyOnly") else {
            return Err(());
        };
        Some(outages && chosen)
    } else {
        None
    };

    let (show_address_line, custom_address_text) = match value.get("addressDisplay") {
        None => (None, None),
        Some(mode) if destination == "chat" => match mode.as_str() {
            Some("hidden") => (Some(false), None),
            Some("full") => (Some(true), None),
            Some("custom") => {
                let name = value
                    .get("customAddressText")
                    .and_then(Value::as_str)
                    .ok_or(())?
                    .trim();
                if name.is_empty()
                    || name.chars().any(char::is_control)
                    || name.chars().count() > 120
                {
                    return Err(());
                }
                (Some(true), Some(name.to_owned()))
            }
            _ => return Err(()),
        },
        _ => return Err(()),
    };

    Ok(Some(SetupWebAppPreferences {
        show_address_line,
        custom_address_text,
        destination,
        notify_on_schedule_changes: schedule,
        notify_on_outage_info_changes: outages,
        dtek_outage_emergency_only: emergency_only,
        reminder_minutes: reminder,
        delete_old_message_on_schedule_update: delete_old,
        pending_private_setup_fingerprint: None,
    }))
}

// ── Setup Preferences & Private Setup Fingerprints (`WebAppPreferences.cs`) ──

/// Returns `true` when `session` is a fresh (non-editing, non-binding, non-group-only) WebApp setup.
#[must_use]
pub fn is_new_webapp_setup(session: &SetupSessionState) -> bool {
    session.editing_subscription_id.is_empty()
        && session.editing_channel_chat_id.is_empty()
        && session.assistant_address_target.is_empty()
        && session.binding_shared_address_id == 0
        && !session.group_only_setup
}

/// Validates whether the submitted setup preferences are supported for `region_id`
/// (`WebAppPreferences.cs:95-103`).
#[must_use]
pub fn setup_preferences_supported(payload: &SetupWebAppAddressPayload, region_id: &str) -> bool {
    let Some(ref preferences) = payload.preferences else {
        return true;
    };
    let dtek = dtek_core::regions::supports_address_collection(Some(region_id));
    (preferences.reminder_minutes == 0 || dtek)
        && (!preferences.notify_on_outage_info_changes
            || (dtek
                && payload.kind.eq_ignore_ascii_case("addressSelection")
                && !payload.house.trim().is_empty()
                && (!payload.street.trim().is_empty()
                    || payload
                        .city
                        .as_deref()
                        .is_some_and(|c| !c.trim().is_empty()))))
}

/// Applies setup preferences from the WebApp onto a newly created subscription
/// (`WebAppPreferences.cs:105-115`).
pub fn apply_setup_preferences(
    row: &mut ChannelSubscriptionState,
    preferences: &SetupWebAppPreferences,
) {
    if let Some(show) = preferences.show_address_line {
        let appearance = row
            .post_appearance_settings
            .get_or_insert_with(Default::default);
        appearance.show_address_line = show;
        appearance.custom_address_text = preferences.custom_address_text.clone();
    }
    row.notify_on_schedule_changes = preferences.notify_on_schedule_changes;
    row.notify_on_outage_info_changes =
        preferences.notify_on_outage_info_changes && supports_dtek_house_outage_notifications(row);
    row.dtek_outage_emergency_only =
        row.notify_on_outage_info_changes && preferences.dtek_outage_emergency_only.unwrap_or(true);
    row.delete_old_message_on_schedule_update = preferences.delete_old_message_on_schedule_update;
    row.reminder_minutes = if supports_schedule_reminders(row) {
        preferences.reminder_minutes
    } else {
        0
    };
    row.reminder_configured_at_utc = if row.reminder_minutes == 0 {
        None
    } else {
        Some(Utc::now())
    };
}

/// Returns `true` if `session` requested immediate private-chat finalization from the WebApp
/// (`WebAppPreferences.cs:117-119`).
#[must_use]
pub fn is_webapp_private_setup(session: &SetupSessionState) -> bool {
    is_new_webapp_setup(session)
        && session
            .web_app_preferences
            .as_ref()
            .is_some_and(|p| p.destination == "private")
        && session.user_id > 0
        && session.chat_id == session.user_id
}

/// Computes the deterministic SHA-256 fingerprint binding a pending private WebApp setup
/// to its exact submitted payload (`WebAppPreferences.cs:121-137`).
#[must_use]
pub fn private_setup_fingerprint(session: &SetupSessionState, payload_hash: &str) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Payload<'a> {
        #[serde(rename = "payloadHash")]
        payload_hash: &'a str,
        user_id: i64,
        chat_id: i64,
        setup_web_app_launch_id: &'a str,
        region_id: Option<&'a str>,
        city: Option<&'a str>,
        street: Option<&'a str>,
        house: Option<&'a str>,
        setup_manual_group_key: &'a str,
        setup_suggested_group_key: &'a str,
        setup_line_id: &'a str,
        setup_line_label: &'a str,
        destination: &'a str,
        notify_on_schedule_changes: bool,
        notify_on_outage_info_changes: bool,
        reminder_minutes: i32,
        delete_old_message_on_schedule_update: bool,
    }

    let default_prefs = SetupWebAppPreferences::default();
    let prefs = session
        .web_app_preferences
        .as_ref()
        .unwrap_or(&default_prefs);

    let data = Payload {
        payload_hash,
        user_id: session.user_id,
        chat_id: session.chat_id,
        setup_web_app_launch_id: &session.setup_web_app_launch_id,
        region_id: session.region_id.as_deref(),
        city: session.city.as_deref(),
        street: session.street.as_deref(),
        house: session.house.as_deref(),
        setup_manual_group_key: &session.setup_manual_group_key,
        setup_suggested_group_key: &session.setup_suggested_group_key,
        setup_line_id: &session.setup_line_id,
        setup_line_label: &session.setup_line_label,
        destination: &prefs.destination,
        notify_on_schedule_changes: prefs.notify_on_schedule_changes,
        notify_on_outage_info_changes: prefs.notify_on_outage_info_changes,
        reminder_minutes: prefs.reminder_minutes,
        delete_old_message_on_schedule_update: prefs.delete_old_message_on_schedule_update,
    };

    let serialized = serde_json::to_string(&data).unwrap_or_default();
    let fingerprint = sha256_upper(serialized.as_bytes());
    if prefs.dtek_outage_emergency_only == Some(true) {
        sha256_upper(format!("{fingerprint}|dtek-emergency-only").as_bytes())
    } else {
        fingerprint
    }
}

/// Returns `true` when `session` was interrupted after persisting a private WebApp address
/// and is being retried with the exact same queued receipt (`WebAppPreferences.cs:139-144`).
#[must_use]
pub fn is_pending_private_webapp_submission(
    state: &BotRuntimeState,
    session: &SetupSessionState,
) -> bool {
    if !is_webapp_private_setup(session)
        || session.step != SetupStep::AwaitChannel
        || !session.setup_web_app_launch_consumed
        || session.use_chat_fallback_mode
    {
        return false;
    }
    let Some(ref receipt) = state.active_queued_webapp_receipt else {
        return false;
    };
    let Some(ref prefs) = session.web_app_preferences else {
        return false;
    };
    receipt.user_id == session.user_id
        && receipt.launch_id == session.setup_web_app_launch_id
        && prefs.pending_private_setup_fingerprint.as_deref()
            == Some(private_setup_fingerprint(session, &receipt.payload_hash).as_str())
}

// ── Payload Parsers ──────────────────────────────────────────────────────────

/// Parses a setup WebApp address/group selection JSON payload (`HostedService.cs:14229-14296`).
pub fn try_parse_webapp_address_payload(
    raw_data: &str,
) -> Result<SetupWebAppAddressPayload, String> {
    if raw_data.trim().is_empty() {
        return Err("empty payload".to_string());
    }
    let root = parse_json_unique_keys(raw_data)?;
    if !root.is_object() {
        return Err("payload is not an object".to_string());
    }
    let kind = try_read_json_str(&root, "type").unwrap_or_else(|| "addressSelection".to_string());
    if !kind.eq_ignore_ascii_case("addressSelection")
        && !kind.eq_ignore_ascii_case("groupSelection")
    {
        return Err("unsupported payload type".to_string());
    }
    let preferences =
        try_read_setup_preferences(&root).map_err(|()| "invalid setup preferences".to_string())?;

    let region_id = try_read_json_str(&root, "regionId").unwrap_or_default();
    if region_id.trim().is_empty() {
        return Err("regionId is missing".to_string());
    }

    Ok(SetupWebAppAddressPayload {
        kind,
        region_id,
        city: try_read_json_str(&root, "city"),
        street: try_read_json_str(&root, "street").unwrap_or_default(),
        house: try_read_json_str(&root, "house").unwrap_or_default(),
        group_key: try_read_json_str(&root, "groupKey"),
        group_selection_mode: try_read_json_str(&root, "groupSelectionMode"),
        line_id: try_read_json_str(&root, "lineId"),
        line_label: try_read_json_str(&root, "lineLabel"),
        address_confirmed: try_read_json_bool(&root, "addressConfirmed"),
        group_confirmed: try_read_json_bool(&root, "groupConfirmed"),
        preferences,
    })
}

/// Parses a full `subscriptionSettings` WebApp payload (`WebAppPreferences.cs:173-198`).
#[must_use]
pub fn try_parse_subscription_settings_webapp_data(
    raw_data: &str,
) -> Option<(
    String,
    PostAppearanceWebAppUpdate,
    SubscriptionWebAppPreferences,
)> {
    let root = parse_json_unique_keys(raw_data).ok()?;
    if !root.is_object()
        || try_read_json_str(&root, "type").as_deref() != Some("subscriptionSettings")
    {
        return None;
    }
    let subscription_id = try_read_json_str(&root, "subscriptionId").filter(|s| !s.is_empty())?;
    let appearance = root.get("settings")?;
    if !appearance.is_object() {
        return None;
    }
    let prefs_val = root.get("preferences")?;
    if !prefs_val.is_object() {
        return None;
    }

    let enabled = try_read_required_bool(prefs_val, "enabled")?;
    let schedule = try_read_required_bool(prefs_val, "notifyOnScheduleChanges")?;
    let outages = try_read_required_bool(prefs_val, "notifyOnOutageInfoChanges")?;
    let emergency = try_read_required_bool(prefs_val, "dtekOutageEmergencyOnly")?;
    let restoration = try_read_required_bool(prefs_val, "notifyOnRestorationTimeChanges")?;
    let delete_old = try_read_required_bool(prefs_val, "deleteOldMessageOnScheduleUpdate")?;
    let reminder = try_read_reminder_minutes(prefs_val)?;

    let settings = PostAppearanceWebAppUpdate::from_json_value(appearance)?;
    let preferences = SubscriptionWebAppPreferences {
        enabled,
        notify_on_schedule_changes: schedule,
        notify_on_outage_info_changes: outages,
        dtek_outage_emergency_only: emergency,
        notify_on_restoration_time_changes: restoration,
        reminder_minutes: reminder,
        delete_old_message_on_schedule_update: delete_old,
    };
    Some((subscription_id, settings, preferences))
}

fn read_subscription_preferences(row: &ChannelSubscriptionState) -> SubscriptionWebAppPreferences {
    SubscriptionWebAppPreferences {
        enabled: row.enabled,
        notify_on_schedule_changes: row.notify_on_schedule_changes,
        notify_on_outage_info_changes: row.notify_on_outage_info_changes,
        dtek_outage_emergency_only: row.dtek_outage_emergency_only,
        notify_on_restoration_time_changes: row.notify_on_restoration_time_changes,
        reminder_minutes: row.reminder_minutes,
        delete_old_message_on_schedule_update: row.delete_old_message_on_schedule_update,
    }
}

fn apply_subscription_preferences(
    row: &mut ChannelSubscriptionState,
    preferences: SubscriptionWebAppPreferences,
) {
    row.enabled = preferences.enabled;
    row.notify_on_schedule_changes = preferences.notify_on_schedule_changes;
    row.notify_on_outage_info_changes = preferences.notify_on_outage_info_changes;
    row.dtek_outage_emergency_only = preferences.dtek_outage_emergency_only;
    row.notify_on_restoration_time_changes = preferences.notify_on_restoration_time_changes;
    row.delete_old_message_on_schedule_update = preferences.delete_old_message_on_schedule_update;
    if row.reminder_minutes != preferences.reminder_minutes {
        row.reminder_configured_at_utc = Some(Utc::now());
    }
    row.reminder_minutes = preferences.reminder_minutes;
}

// ── Launch Token Validation & Setup Selection Guards ─────────────────────────

fn try_validate_submitted_launch(
    raw_data: &str,
    config: &BotRuntimeConfig,
    now_utc: DateTime<Utc>,
) -> Option<TelegramWebAppLaunchIdentity> {
    let root = parse_json_unique_keys(raw_data).ok()?;
    if !root.is_object() {
        return None;
    }
    let token = root.get("launchToken")?.as_str()?;
    let launch_id = root.get("launchId")?.as_str()?;
    let identity =
        TelegramWebAppLaunchToken::try_validate(Some(token), &config.bot.bot_token, now_utc)?;
    (identity.launch_id == launch_id).then_some(identity)
}

fn is_current_setup_webapp_selection(
    state: &BotRuntimeState,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
    raw_data: &str,
) -> bool {
    let data_api_on = crate::fsm::helpers::data_api_enabled(ports, config);
    if !config.bot.setup_web_app_authentication_enabled
        && !data_api_on
        && session.setup_web_app_launch_id.is_empty()
    {
        return true;
    }

    let key = session.user_id.to_string();
    let Some(active) = state.persistent.setup_sessions.get(&key) else {
        return false;
    };
    if active.setup_web_app_launch_id != session.setup_web_app_launch_id
        || active.chat_id != active.user_id
        || active.step != SetupStep::AwaitRegion
        || active.use_chat_fallback_mode
        || active.setup_web_app_launch_consumed
        || active.setup_web_app_launch_id.is_empty()
    {
        return false;
    }

    let Some(identity) = try_validate_submitted_launch(raw_data, config, Utc::now()) else {
        return false;
    };
    identity.user_id == active.user_id
        && identity.scope == TelegramWebAppLaunchToken::CATALOG_SCOPE
        && identity.subscription_id.is_empty()
        && identity.launch_id == active.setup_web_app_launch_id
}

fn consume_setup_webapp_selection(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
) {
    let data_api_on = crate::fsm::helpers::data_api_enabled(ports, config);
    let mut s = state.borrow_mut();
    if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
        if config.bot.setup_web_app_authentication_enabled
            || data_api_on
            || !sess.setup_web_app_launch_id.is_empty()
        {
            sess.setup_web_app_launch_consumed = true;
        }
        sess.updated_at_utc = Utc::now();
        s.state_dirty = true;
    }
}

async fn flush_accepted_webapp_submission(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> BotResult<bool> {
    let (receipt, has_staged) = {
        let s = state.borrow();
        let Some(r) = s.active_queued_webapp_receipt.clone() else {
            return Ok(false);
        };
        let key = format!("{}:{}", r.user_id, r.launch_id);
        let staged = s.persistent.pending_web_app_receipts.contains_key(&key);
        (r, staged)
    };
    if has_staged {
        save_state_snapshot(state, ports, config).await?;
    }
    ports
        .state_store
        .has_accepted_webapp_submission(
            &config.state_db_path(),
            receipt.user_id,
            &receipt.launch_id,
            &receipt.payload_hash,
        )
        .await
}

// ── Setup WebApp Data Application (`HostedService.cs:2893-3131`) ─────────────

async fn handle_setup_webapp_data(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    raw_data: &str,
) -> BotResult<()> {
    let Some(session) = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&user_id.to_string())
        .cloned()
    else {
        return Ok(());
    };

    if session.group_only_setup {
        let _ = send_private_text_safe(
            state,
            ports,
            config,
            session.chat_id,
            "Це налаштування лише за групою. Для додавання адреси відкрийте /setup.",
            true,
        )
        .await?;
        return Ok(());
    }

    let is_current = {
        let s = state.borrow();
        is_current_setup_webapp_selection(&s, ports, config, &session, raw_data)
    };
    if !is_current {
        let notice = if session.setup_web_app_launch_consumed {
            "Цей вибір уже прийнято. Продовжуйте налаштування в повідомленні бота."
        } else {
            "Ця форма вже неактуальна. Продовжте поточне налаштування або відкрийте /setup, щоб вибрати адресу знову."
        };
        send_navigation_failure(state, ports, config, session.chat_id, notice).await?;
        return Ok(());
    }

    let payload = match try_parse_webapp_address_payload(raw_data) {
        Ok(p) => p,
        Err(parse_err) => {
            send_navigation_failure(
                state,
                ports,
                config,
                session.chat_id,
                &format!("Не вдалося розпізнати дані з Web App: {parse_err}"),
            )
            .await?;
            return Ok(());
        }
    };

    let Some(region_id) = try_resolve_region(ports, config, &payload.region_id) else {
        send_navigation_failure(
            state,
            ports,
            config,
            session.chat_id,
            "Web App передав невідомий регіон. Відкрийте форму ще раз і повторіть вибір.",
        )
        .await?;
        return Ok(());
    };

    if is_new_webapp_setup(&session) && !setup_preferences_supported(&payload, &region_id) {
        send_navigation_failure(
            state,
            ports,
            config,
            session.chat_id,
            "Обрані сповіщення недоступні для цієї адреси або регіону. Перевірте налаштування у формі.",
        )
        .await?;
        return Ok(());
    }

    if is_oe_region(Some(&region_id)) && !payload.kind.eq_ignore_ascii_case("groupSelection") {
        send_navigation_failure(
            state,
            ports,
            config,
            session.chat_id,
            "Для цього регіону оберіть графік за групою. Пошук адрес недоступний.",
        )
        .await?;
        return Ok(());
    }

    if payload.kind.eq_ignore_ascii_case("groupSelection") {
        if !session.editing_subscription_id.trim().is_empty() {
            explain_group_only_selection_during_address_edit(state, ports, config, session.chat_id)
                .await?;
            return Ok(());
        }
        let Some(normalized_group) = crate::parsing::normalize_region_group(
            &region_id,
            payload.group_key.as_deref().unwrap_or(""),
        ) else {
            send_navigation_failure(
                state,
                ports,
                config,
                session.chat_id,
                "Web App передав невірну групу. Оберіть групу зі списку для цього регіону.",
            )
            .await?;
            return Ok(());
        };
        let include_city = requires_city(config, &region_id);
        let trimmed_city = payload.city.as_deref().map(str::trim).unwrap_or("");
        if include_city && trimmed_city.is_empty() {
            send_navigation_failure(
                state,
                ports,
                config,
                session.chat_id,
                "Web App не передав населений пункт для вибору групи. Спробуйте ще раз.",
            )
            .await?;
            return Ok(());
        }

        consume_setup_webapp_selection(state, ports, config, user_id);
        {
            let mut s = state.borrow_mut();
            if let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) {
                if is_new_webapp_setup(sess) {
                    sess.web_app_preferences = payload.preferences.clone();
                }
                sess.region_id = Some(region_id);
                sess.city = Some(if include_city {
                    trimmed_city.to_string()
                } else {
                    String::new()
                });
                sess.street = Some(String::new());
                sess.house = Some(String::new());
                sess.setup_manual_group_key = normalized_group;
                sess.setup_suggested_group_key.clear();
                sess.use_chat_fallback_mode = false;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        }
        move_to_await_channel_step(state, ports, config, user_id).await?;
        return Ok(());
    }

    let include_city = requires_city(config, &region_id);
    let trimmed_city = payload.city.as_deref().map(str::trim).unwrap_or("");
    if include_city && trimmed_city.is_empty() {
        send_navigation_failure(
            state,
            ports,
            config,
            session.chat_id,
            "Web App не передав місто. Спробуйте ще раз.",
        )
        .await?;
        return Ok(());
    }

    let allow_empty_street =
        uses_data_api(ports, config, &region_id) && include_city && payload.street.is_empty();
    if (payload.street.trim().is_empty() && !allow_empty_street) || payload.house.trim().is_empty()
    {
        send_navigation_failure(
            state,
            ports,
            config,
            session.chat_id,
            "Web App передав неповну адресу. Спробуйте ще раз.",
        )
        .await?;
        return Ok(());
    }

    let normalized_street = payload.street.trim().to_string();
    let normalized_house = payload.house.trim().to_string();
    let has_confirmed_flow = payload.address_confirmed && payload.group_confirmed;
    let selected_group_mode = payload
        .group_selection_mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_string());

    let confirmed_group = if has_confirmed_flow {
        let Some(norm_grp) =
            try_normalize_manual_group_key(payload.group_key.as_deref().unwrap_or(""))
        else {
            send_navigation_failure(
                state,
                ports,
                config,
                session.chat_id,
                "Не вдалося підтвердити групу. Перевірте вибір у формі та спробуйте ще раз.",
            )
            .await?;
            return Ok(());
        };
        if selected_group_mode != "auto" && selected_group_mode != "manual" {
            send_navigation_failure(
                state,
                ports,
                config,
                session.chat_id,
                "Не вдалося підтвердити групу. Перевірте вибір у формі та спробуйте ще раз.",
            )
            .await?;
            return Ok(());
        }
        Some(norm_grp)
    } else {
        None
    };

    consume_setup_webapp_selection(state, ports, config, user_id);
    let (is_editing, wizard_mid) = {
        let mut s = state.borrow_mut();
        let Some(sess) = s.persistent.setup_sessions.get_mut(&user_id.to_string()) else {
            return Ok(());
        };
        if is_new_webapp_setup(sess) {
            sess.web_app_preferences = payload.preferences.clone();
        }
        sess.region_id = Some(region_id);
        sess.city = Some(if include_city {
            trimmed_city.to_string()
        } else {
            String::new()
        });
        sess.street = Some(normalized_street);
        sess.house = None;
        sess.city_candidates.clear();
        sess.street_candidates.clear();
        sess.house_candidates.clear();
        sess.group_candidates.clear();
        sess.city_catalog.clear();
        sess.street_catalog.clear();
        sess.street_catalog_key.clear();
        sess.house_catalog.clear();
        sess.house_catalog_key.clear();
        sess.house_filter_query.clear();
        sess.house_page_index = 0;
        sess.house_keyboard_message_id = None;
        sess.setup_manual_group_key.clear();
        sess.setup_suggested_group_key.clear();
        sess.setup_line_id.clear();
        sess.setup_line_label.clear();
        sess.use_chat_fallback_mode = false;

        if let Some(ref grp) = confirmed_group {
            sess.house = Some(normalized_house.clone());
            if selected_group_mode == "manual" {
                sess.setup_manual_group_key = grp.clone();
                sess.setup_suggested_group_key.clear();
                sess.setup_line_id.clear();
                sess.setup_line_label.clear();
            } else {
                sess.setup_manual_group_key.clear();
                sess.setup_suggested_group_key = grp.clone();
                sess.setup_line_id = payload
                    .line_id
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                sess.setup_line_label = payload
                    .line_label
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
            }
        }
        sess.updated_at_utc = Utc::now();
        let editing = !sess.editing_subscription_id.trim().is_empty();
        let wmid = sess.setup_wizard_message_id;
        s.state_dirty = true;
        (editing, wmid)
    };

    if has_confirmed_flow {
        if is_editing {
            apply_edited_address(state, ports, config, user_id, wizard_mid).await?;
        } else {
            move_to_await_channel_step(state, ports, config, user_id).await?;
        }
        return Ok(());
    }

    complete_address_setup(state, ports, config, user_id, &normalized_house).await
}

// ── Subscription Settings WebApp Application (`WebAppPreferences.cs:200-252`) ─

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# WebApp handler signature"
)]
async fn handle_subscription_settings_webapp_data(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    subscription_id: &str,
    mut update: PostAppearanceWebAppUpdate,
    preferences: SubscriptionWebAppPreferences,
    expected_fingerprint: &str,
) -> BotResult<bool> {
    let (previous_prefs, previous_reminder_at, previous_appearance, previous_updated_at) = {
        let mut s = state.borrow_mut();
        let Some(current) = s.persistent.subscriptions.get_mut(subscription_id) else {
            return Ok(false);
        };
        if current.owner_user_id != user_id
            || expected_fingerprint != post_appearance_launch_fingerprint(current)
        {
            return Ok(false);
        }
        // Unsupported legacy values may be retained or disabled, never newly enabled.
        if (!supports_schedule_reminders(current)
            && preferences.reminder_minutes != 0
            && preferences.reminder_minutes != current.reminder_minutes)
            || (!supports_dtek_house_outage_notifications(current)
                && preferences.notify_on_outage_info_changes
                && !current.notify_on_outage_info_changes)
        {
            return Ok(false);
        }

        let prev_prefs = read_subscription_preferences(current);
        let prev_rem_at = current.reminder_configured_at_utc;
        let prev_pa = current.post_appearance_settings.clone();
        let prev_upd = current.updated_at_utc;

        update.inherit_omitted_image_template_fields(current.post_appearance_settings.as_ref());
        if normalize_post_appearance_settings(&mut update.settings, ports.renderer.as_ref())
            .is_err()
        {
            return Ok(false);
        }

        apply_subscription_preferences(current, preferences);
        current.post_appearance_settings = Some(update.settings);
        current.updated_at_utc = Utc::now();
        s.state_dirty = true;
        s.mark_pending_webapp_submission_accepted();

        (prev_prefs, prev_rem_at, prev_pa, prev_upd)
    };

    if let Err(err) = save_state_snapshot(state, ports, config).await {
        let mut s = state.borrow_mut();
        if let Some(sub) = s.persistent.subscriptions.get_mut(subscription_id) {
            apply_subscription_preferences(sub, previous_prefs);
            sub.reminder_configured_at_utc = previous_reminder_at;
            sub.post_appearance_settings = previous_appearance;
            sub.updated_at_utc = previous_updated_at;
        }
        s.discard_pending_webapp_submission_accepted();
        s.state_dirty = true;
        s.publish_snapshot();
        return Err(err);
    }

    let updated_sub = state
        .borrow()
        .persistent
        .subscriptions
        .get(subscription_id)
        .cloned();
    let Some(subscription) = updated_sub else {
        return Ok(true);
    };

    let refresh_notice = if subscription.enabled
        && !previous_prefs.enabled
        && super::schedule_view::access_issue(&subscription)
    {
        Some(
            super::helpers::queue_interactive_sync(
                state,
                ports,
                config,
                user_id,
                user_id,
                Some(subscription_id),
                false,
                "manual",
            )
            .await,
        )
    } else if subscription.enabled
        && has_post_appearance_changed(
            previous_appearance.as_ref(),
            subscription.post_appearance_settings.as_ref(),
        )
    {
        Some(queue_template_refresh(state, ports, config, &subscription).await)
    } else {
        None
    };

    let mut msg = format!(
        "✅ Налаштування збережено.\n🏠 {}",
        sanitize_for_telegram_html(&subscription.address_label)
    );
    if subscription.enabled {
        msg.push_str("\nГрафіки надходитимуть за обраними налаштуваннями.");
    } else {
        msg.push_str("\nНадсилання графіків призупинено. Його можна відновити в налаштуваннях.");
    }
    if let Some(notice) = refresh_notice {
        msg.push('\n');
        msg.push_str(&sanitize_for_telegram_html(&notice));
    }
    let _ = send_main_menu(state, ports, config, user_id, &msg).await?;
    Ok(true)
}

// ── Queued Submission Application (`WebAppSubmissions.cs:177-269`) ───────────

async fn apply_queued_setup_selection(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    identity: &TelegramWebAppLaunchIdentity,
    payload: &str,
) -> BotResult<(bool, String)> {
    if !is_setup_web_app_enabled(ports, config) {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    }

    let (session_opt, is_pending_private, is_current) = {
        let s = state.borrow();
        let sess = s
            .persistent
            .setup_sessions
            .get(&identity.user_id.to_string())
            .cloned();
        let Some(ref active) = sess else {
            return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
        };
        if active.chat_id != identity.user_id
            || active.setup_web_app_launch_id != identity.launch_id
        {
            return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
        }
        let pending_priv = is_pending_private_webapp_submission(&s, active);
        let current = is_current_setup_webapp_selection(&s, ports, config, active, payload);
        (sess, pending_priv, current)
    };

    let Some(session) = session_opt else {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    };

    if session.setup_web_app_launch_consumed {
        if !is_pending_private {
            return Ok((
                false,
                "Цей вибір уже оброблено. Продовжуйте поточне налаштування в боті.".to_string(),
            ));
        }
        let _ = try_complete_private_setup(state, ports, config, identity.user_id).await?;
        return if flush_accepted_webapp_submission(state, ports, config).await? {
            Ok((
                true,
                "Підключення збережено. Графіки надходитимуть у цей бот.".to_string(),
            ))
        } else {
            Ok((
                false,
                "Не вдалося завершити підключення. Продовжте налаштування в боті або відкрийте майстер ще раз.".to_string(),
            ))
        };
    }

    if !is_current {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    }

    let message_id = session.setup_web_app_message_id;
    handle_setup_webapp_data(state, ports, config, identity.user_id, payload).await?;
    if !flush_accepted_webapp_submission(state, ports, config).await? {
        return Ok((
            false,
            "Не вдалося прийняти вибір. Перевірте дані у формі або продовжте налаштування в боті."
                .to_string(),
        ));
    }

    if let Some(mid) = message_id.filter(|&id| id > 0) {
        let same_as_wizard = {
            let mut s = state.borrow_mut();
            if let Some(sess) = s
                .persistent
                .setup_sessions
                .get_mut(&identity.user_id.to_string())
            {
                if sess.setup_wizard_message_id == Some(mid) {
                    sess.setup_web_app_message_id = None;
                    sess.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if same_as_wizard {
            return Ok((
                true,
                "Вибір прийнято. Продовжуйте налаштування в боті.".to_string(),
            ));
        }

        let deletion = ports
            .telegram
            .delete_message(
                &config.bot.bot_token,
                &identity.user_id.to_string(),
                mid,
                SendLane::Interactive,
            )
            .await?;
        if is_delete_message_successful(&deletion) {
            let mut s = state.borrow_mut();
            if let Some(sess) = s
                .persistent
                .setup_sessions
                .get_mut(&identity.user_id.to_string())
            {
                sess.setup_web_app_message_id = None;
                sess.updated_at_utc = Utc::now();
                s.state_dirty = true;
            }
        } else {
            retire_inline_controls(ports, config, identity.user_id, mid).await;
        }
    }

    Ok((
        true,
        "Вибір прийнято. Продовжуйте налаштування в боті.".to_string(),
    ))
}

async fn apply_queued_post_appearance(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    identity: &TelegramWebAppLaunchIdentity,
    payload: &str,
    require_receipt: bool,
) -> BotResult<(bool, String)> {
    if identity.scope != TelegramWebAppLaunchToken::SUBSCRIPTION_SCOPE {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    }

    let full_parsed = try_parse_subscription_settings_webapp_data(payload);
    let legacy_parsed = if full_parsed.is_none() {
        try_parse_post_appearance_webapp_data(payload)
    } else {
        None
    };

    let (is_full, sub_id) = match (&full_parsed, &legacy_parsed) {
        (Some((sid, _, _)), _) => (true, sid.as_str()),
        (None, Some((sid, _))) => (false, sid.as_str()),
        (None, None) => return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string())),
    };

    if sub_id != identity.subscription_id {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    }

    let (current_fingerprint, paused_chat) = {
        let s = state.borrow();
        let Some(row) = s.persistent.subscriptions.get(&identity.subscription_id) else {
            return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
        };
        if row.owner_user_id != identity.user_id {
            return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
        }
        let paused_chat = (!row.enabled && super::schedule_view::access_issue(row))
            .then(|| row.channel_chat_id.clone());
        (post_appearance_launch_fingerprint(row), paused_chat)
    };

    let db_path = config.state_db_path();
    let Some(launch) = ports
        .ops_store
        .read_post_appearance_launch(&db_path, identity.user_id, &identity.subscription_id)
        .await?
    else {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    };

    if launch.id != identity.launch_id
        || launch.canceled
        || launch.consumed
        || launch.expires_at_utc <= Utc::now()
    {
        return Ok((false, OBSOLETE_WEBAPP_FORM_NOTICE.to_string()));
    }
    if launch.fingerprint != current_fingerprint {
        return Ok((
            false,
            "Підключення вже змінилося. Відкрийте налаштування в боті ще раз.".to_string(),
        ));
    }

    if let Some((sid, settings, prefs)) = full_parsed {
        if let Some(chat_id) = paused_chat.filter(|_| prefs.enabled) {
            if !super::helpers::can_resume_chat(state, ports, config, &chat_id, identity.user_id)
                .await
            {
                return Ok((false, super::helpers::RESUME_ACCESS_DENIED.to_string()));
            }
        }
        if !handle_subscription_settings_webapp_data(
            state,
            ports,
            config,
            identity.user_id,
            &sid,
            settings,
            prefs,
            &launch.fingerprint,
        )
        .await?
        {
            return Ok((
                false,
                "Підключення змінилося або обрані параметри недоступні. Відкрийте налаштування в боті ще раз.".to_string(),
            ));
        }
    } else if let Some((sid, settings)) = legacy_parsed {
        if !handle_post_appearance_webapp_data(
            state,
            ports,
            config,
            identity.user_id,
            identity.user_id,
            &sid,
            settings,
        )
        .await?
        {
            return Ok((
                false,
                "Налаштування не збережено. Перевірте шаблон і спробуйте ще раз.".to_string(),
            ));
        }
    }

    if require_receipt && !flush_accepted_webapp_submission(state, ports, config).await? {
        return Ok((
            false,
            "Не вдалося зберегти налаштування. Відкрийте форму в боті ще раз.".to_string(),
        ));
    }

    ports
        .ops_store
        .consume_post_appearance_launch(
            &db_path,
            identity.user_id,
            &identity.subscription_id,
            &identity.launch_id,
        )
        .await?;

    if let Some(mid) = launch.message_id.filter(|&id| id > 0) {
        retire_inline_controls(ports, config, identity.user_id, mid).await;
    }

    Ok((
        true,
        if is_full {
            "Налаштування збережено.".to_string()
        } else {
            "Налаштування вигляду поста збережено.".to_string()
        },
    ))
}

// ── Public Entry Points ──────────────────────────────────────────────────────

/// Computes the Telegram `getUpdates` long-poll timeout, dropping to `2s` whenever a user has
/// an active WebApp catalog form or post-appearance launch so inbox submissions apply promptly
/// (`WebAppSubmissions.cs:16-32`).
pub async fn get_mini_app_aware_poll_timeout(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> BotResult<i32> {
    let configured = config.bot.telegram_get_updates_timeout_seconds;
    if configured <= 2
        || !config.bot.setup_web_app_authentication_enabled
        || !config.bot.setup_web_app_enabled
    {
        return Ok(configured);
    }

    let now = Utc::now();
    let min_updated = now - Duration::seconds(TelegramWebAppLaunchToken::LIFETIME_SECONDS);
    let max_updated = now + Duration::seconds(SETUP_WEBAPP_CLOCK_SKEW_SECONDS);
    let has_catalog_form = {
        let s = state.borrow();
        s.persistent.setup_sessions.values().any(|session| {
            session.step == SetupStep::AwaitRegion
                && session.chat_id == session.user_id
                && !session.use_chat_fallback_mode
                && !session.setup_web_app_launch_consumed
                && !session.setup_web_app_launch_id.is_empty()
                && session.updated_at_utc > min_updated
                && session.updated_at_utc <= max_updated
        })
    };
    if has_catalog_form {
        return Ok(2);
    }

    let has_active_launch = ports
        .ops_store
        .has_active_post_appearance_launch(&config.state_db_path(), now)
        .await?;
    Ok(if has_active_launch { 2 } else { configured })
}

/// Processes pending WebApp submissions from `webapp-inbox/webapp-submissions.db`
/// with HMAC/grant validation, receipt deduplication, transactional apply, and per-submission
/// exponential retry backoff (`WebAppSubmissions.cs:36-131`).
///
/// Returns the number of submissions processed (completed or deduplicated) in this pass.
pub async fn process_pending_webapp_submissions(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> BotResult<usize> {
    let inbox_path = config.webapp_inbox_db_path();
    let now = Utc::now();
    let pending = ports
        .ops_store
        .read_pending_webapp_submissions(&inbox_path, now, WEBAPP_SUBMISSIONS_BATCH_LIMIT)
        .await?;

    {
        let mut s = state.borrow_mut();
        let cutoff = now - Duration::minutes(WEBAPP_RETRY_PRUNE_MINUTES);
        s.webapp_submission_retries
            .retain(|_, (_, next_attempt)| *next_attempt >= cutoff);
    }

    let mut processed = 0usize;
    for submission in pending {
        let retry_key = (submission.user_id, submission.launch_id.clone());
        let prev_attempts = {
            let s = state.borrow();
            if let Some(&(attempts, next_attempt)) = s.webapp_submission_retries.get(&retry_key) {
                if next_attempt > now {
                    continue;
                }
                attempts
            } else {
                0
            }
        };

        match process_single_webapp_submission(state, ports, config, &submission).await {
            Ok(()) => {
                state
                    .borrow_mut()
                    .webapp_submission_retries
                    .remove(&retry_key);
                processed += 1;
            }
            Err(_) => {
                // First retry is immediate; subsequent retries wait 5, 10, 20, 40, 60s.
                let attempts = prev_attempts.saturating_add(1);
                let next_attempt = if attempts == 1 {
                    now
                } else {
                    let shift = attempts.saturating_sub(2).min(4);
                    let delay_secs = i64::from(5u32.saturating_mul(1u32 << shift)).min(60);
                    now + Duration::seconds(delay_secs)
                };
                state
                    .borrow_mut()
                    .webapp_submission_retries
                    .insert(retry_key, (attempts, next_attempt));
            }
        }
    }

    Ok(processed)
}

async fn process_single_webapp_submission(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    submission: &WebAppSubmissionRow,
) -> BotResult<()> {
    let inbox_path = config.webapp_inbox_db_path();
    let state_db = config.state_db_path();
    let now = Utc::now();

    let identity = if submission.scope == TEMPLATE_EDITOR_SUBMISSION_SCOPE {
        match validate_template_editor_submission(ports, config, submission, now).await? {
            Some(id) => id,
            None => {
                ports
                    .ops_store
                    .complete_webapp_submission(
                        &inbox_path,
                        submission.user_id,
                        &submission.launch_id,
                        false,
                        EXPIRED_TEMPLATE_EDITOR_NOTICE,
                        now,
                    )
                    .await?;
                return Ok(());
            }
        }
    } else {
        match try_validate_submitted_launch(&submission.payload_json, config, now) {
            Some(id)
                if id.user_id == submission.user_id
                    && id.launch_id == submission.launch_id
                    && id.scope == submission.scope
                    && id.subscription_id == submission.subscription_id
                    && id.expires_at_utc == submission.expires_at_utc =>
            {
                id
            }
            _ => {
                ports
                    .ops_store
                    .complete_webapp_submission(
                        &inbox_path,
                        submission.user_id,
                        &submission.launch_id,
                        false,
                        OBSOLETE_WEBAPP_FORM_NOTICE,
                        now,
                    )
                    .await?;
                return Ok(());
            }
        }
    };

    let receipt = WebAppSubmissionReceipt {
        user_id: identity.user_id,
        launch_id: identity.launch_id.clone(),
        payload_hash: sha256_upper(submission.payload_json.as_bytes()),
        accepted_at_utc: now,
    };
    let receipt_key = format!("{}:{}", receipt.user_id, receipt.launch_id);

    let staged_matches = {
        let s = state.borrow();
        s.persistent
            .pending_web_app_receipts
            .get(&receipt_key)
            .is_some_and(|staged| staged.payload_hash == receipt.payload_hash)
    };
    if staged_matches {
        save_state_snapshot(state, ports, config).await?;
    }

    if ports
        .state_store
        .has_accepted_webapp_submission(
            &state_db,
            identity.user_id,
            &identity.launch_id,
            &receipt.payload_hash,
        )
        .await?
    {
        let dup_msg = if identity.scope == TEMPLATE_EDITOR_SUBMISSION_SCOPE {
            "Шаблон уже збережено в боті."
        } else {
            "Вибір уже прийнято. Продовжуйте в боті."
        };
        ports
            .ops_store
            .complete_webapp_submission(
                &inbox_path,
                identity.user_id,
                &identity.launch_id,
                true,
                dup_msg,
                now,
            )
            .await?;
        return Ok(());
    }

    state.borrow_mut().active_queued_webapp_receipt = Some(receipt);
    let apply_res = if identity.scope == TelegramWebAppLaunchToken::CATALOG_SCOPE {
        apply_queued_setup_selection(state, ports, config, &identity, &submission.payload_json)
            .await
    } else if identity.scope == TEMPLATE_EDITOR_SUBMISSION_SCOPE {
        apply_queued_template_editor(state, ports, config, &identity, &submission.payload_json)
            .await
    } else {
        apply_queued_post_appearance(
            state,
            ports,
            config,
            &identity,
            &submission.payload_json,
            true,
        )
        .await
    };
    state.borrow_mut().active_queued_webapp_receipt = None;

    let (success, message) = apply_res?;

    if state.borrow().state_dirty {
        save_state_snapshot(state, ports, config).await?;
    }

    ports
        .ops_store
        .complete_webapp_submission(
            &inbox_path,
            identity.user_id,
            &identity.launch_id,
            success,
            &message,
            Utc::now(),
        )
        .await
}

/// Handles inline Telegram `message.web_app_data` payloads sent directly to the bot chat
/// (`UpdateCommandRouting.cs:128-142, 182-202, 224-252`).
///
/// Returns `Ok(true)` if the WebApp payload was consumed.
pub async fn handle_webapp_data_message(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    message_id: i32,
    raw_data: &str,
) -> BotResult<bool> {
    if raw_data.trim().is_empty() {
        return Ok(false);
    }

    // 1. Full subscriptionSettings WebApp reply
    if try_parse_subscription_settings_webapp_data(raw_data).is_some() {
        match try_validate_submitted_launch(raw_data, config, Utc::now()) {
            Some(identity) if identity.user_id == user_id => {
                let (success, msg) =
                    apply_queued_post_appearance(state, ports, config, &identity, raw_data, false)
                        .await?;
                if !success {
                    let _ =
                        send_private_text_safe(state, ports, config, user_id, &msg, false).await?;
                }
            }
            _ => {
                let _ = send_private_text_safe(
                    state,
                    ports,
                    config,
                    user_id,
                    OBSOLETE_WEBAPP_FORM_NOTICE,
                    false,
                )
                .await?;
            }
        }
        try_delete_message_silently(ports, config, chat_id, message_id).await;
        return Ok(true);
    }

    // 2. Legacy postAppearanceSettings WebApp reply
    if let Some((sub_id, settings)) = try_parse_post_appearance_webapp_data(raw_data) {
        if config.bot.setup_web_app_authentication_enabled
            || crate::fsm::helpers::data_api_enabled(ports, config)
        {
            match try_validate_submitted_launch(raw_data, config, Utc::now()) {
                Some(identity) if identity.user_id == user_id => {
                    let (success, msg) = apply_queued_post_appearance(
                        state, ports, config, &identity, raw_data, false,
                    )
                    .await?;
                    if !success {
                        let _ = send_private_text_safe(state, ports, config, user_id, &msg, false)
                            .await?;
                    }
                }
                _ => {
                    let _ = send_private_text_safe(
                        state,
                        ports,
                        config,
                        user_id,
                        OBSOLETE_WEBAPP_FORM_NOTICE,
                        false,
                    )
                    .await?;
                }
            }
        } else {
            let _ = handle_post_appearance_webapp_data(
                state, ports, config, chat_id, user_id, &sub_id, settings,
            )
            .await?;
        }
        try_delete_message_silently(ports, config, chat_id, message_id).await;
        return Ok(true);
    }

    // 3. Setup session address/group WebApp reply
    let has_session = state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&user_id.to_string());

    if has_session {
        state
            .borrow_mut()
            .set_assistant_mode_enabled(user_id, false);
        if !is_setup_web_app_enabled(ports, config) {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                chat_id,
                "Вибір адреси через Web App вимкнено. Продовжуйте налаштування у чаті.",
                false,
            )
            .await?;
            return Ok(true);
        }
        handle_setup_webapp_data(state, ports, config, user_id, raw_data).await?;
        try_delete_message_silently(ports, config, chat_id, message_id).await;
        return Ok(true);
    }

    let notice = if !is_setup_web_app_enabled(ports, config) {
        "Вибір адреси через Web App вимкнено."
    } else {
        "Спочатку надішліть /setup, після цього скористайтесь кнопкою Web App."
    };
    let _ = send_private_text_safe(state, ports, config, chat_id, notice, false).await?;
    Ok(true)
}
