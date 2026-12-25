//! Comprehensive async unit tests for the `fsm` subsystem using `MockBotHarness`.
//!
//! Covers:
//! - Private commands (`/start`, `/menu`, `/help`, `/status`, `/settings`, `/channels`, `/manage`,
//!   `/sync`, `/edit`, `/setgroup`, `/cancel`, `/menu_advanced_on`/`off`, sibling/unknown commands)
//! - Full 10-step `SetupSession` wizard (region -> mode -> city -> street -> paginated houses ->
//!   address confirmation -> address group confirmation -> manual group selection -> channel ->
//!   private finalization + persistence + interactive sync enqueue)
//! - Stale view revision (`|r<N>`) and obsolete message ID callback rejection
//! - Data API quota limit screen & `quota:group` / `quota:allgroups` + Back navigation
//! - Channel `/link <code>` flow with forum topic metadata and owner/admin authorization guards
//! - `manage:*` callbacks with configuration-fingerprint freshness, toggles, reminders (0/15/30),
//!   600s confirmation expiry (`delete_ok`, `group_auto`), group change/pick, history, service info,
//!   and schedule day preview/send
//! - Post appearance toggles, presets, reset preserving quiet hours, and `has_post_appearance_changed`
//! - `get_mini_app_aware_poll_timeout`, `process_pending_webapp_submissions` (catalog setup with
//!   private auto-finalize + receipt deduplication, `subscriptionSettings` apply & HTML validation,
//!   24h `template_editor` grants for `quiet`, `quiet-refresh`, `announce`, and expired grants),
//!   and inline `handle_webapp_data_message`.

use std::cell::RefCell;
use std::rc::Rc;

use chrono::{Duration, Utc};
use serde_json::json;

use dtek_core::auth::TelegramWebAppLaunchToken;
use dtek_core::models::{
    ChannelSubscriptionState, DayMessageState, DtekAddressLookupResult, DtekDataApiUser,
    DtekRegionSnapshot, PostAppearanceSettings, QuietHoursRange, SetupSessionState, SetupStep,
    SubscriptionChangeHistoryItem, TelegramChatDto, TelegramChatInfo, TelegramChatMemberInfo,
    TelegramForumTopicCreatedDto, TelegramMessageDto, TelegramUserDto,
};

use crate::fingerprints::sha256_upper;
use crate::fsm::helpers::{
    build_address_label_exact, EXPIRED_TEMPLATE_EDITOR_NOTICE, TEMPLATE_EDITOR_QUIET_REFRESH_KIND,
    TEMPLATE_EDITOR_SUBMISSION_SCOPE, TEMPLATE_EDITOR_SYNC_KIND,
};
use crate::fsm::manage::{
    manage_confirmation_callback, manage_group_pick_callback, manage_reminder_callback,
    manage_state_callback,
};
use crate::fsm::post_appearance::{
    activate_post_appearance_launch, manage_appearance_preset_callback,
    manage_appearance_toggle_callback, prepare_post_appearance_launch,
};
use crate::fsm::template_editor::issue_template_editor_grant;
use crate::fsm::{
    build_main_menu_buttons, get_mini_app_aware_poll_timeout, handle_channel_link_code,
    handle_manage_callback, handle_private_command, handle_setup_callback, handle_setup_message,
    handle_webapp_data_message, has_post_appearance_changed, process_pending_webapp_submissions,
    start_setup,
};
use crate::parsing::{build_manage_target_payload, try_parse_manage_callback_data};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, WebAppSubmissionRow};
use crate::state::BotRuntimeState;
use crate::test_doubles::{MockBotHarness, RecordedTelegramCall};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[expect(
    clippy::too_many_arguments,
    reason = "Test helper forwarding directly to handle_manage_callback"
)]
async fn dispatch_manage_cb(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    mid: i32,
    cb_id: &str,
    raw_data: &str,
) -> TestResult {
    let (action, payload) = try_parse_manage_callback_data(Some(raw_data))
        .ok_or_else(|| format!("invalid manage callback data: {raw_data}"))?;
    handle_manage_callback(
        state, ports, config, chat_id, user_id, mid, cb_id, &action, &payload,
    )
    .await?;
    Ok(())
}

fn make_test_config() -> BotRuntimeConfig {
    let mut cfg = BotRuntimeConfig::default();
    cfg.bot.bot_token = "123456:TEST_BOT_TOKEN_FOR_FSM_UNIT_TESTS".to_string();
    cfg.bot.telegram_get_updates_timeout_seconds = 30;
    cfg.bot.setup_web_app_enabled = false;
    cfg.bot.setup_web_app_authentication_enabled = true;
    cfg.bot.setup_web_app_url = "https://bot.example.com/webapp".to_string();
    cfg.bot.admin_user_ids = vec![999];
    cfg.bot.regions_without_city = vec!["kyiv".to_string()];
    cfg.bot.region_sources.insert(
        "kyiv".to_string(),
        "https://www.dtek-kem.com.ua/ua/shutdowns".to_string(),
    );
    cfg.bot.region_sources.insert(
        "kyiv_obl".to_string(),
        "https://www.dtek-krem.com.ua/ua/shutdowns".to_string(),
    );
    cfg.bot
        .region_affiliations
        .insert("kyiv".to_string(), "м. Київ".to_string());
    cfg.bot
        .region_affiliations
        .insert("kyiv_obl".to_string(), "Київська область".to_string());
    cfg.base_directory = std::path::PathBuf::from("test_data");
    cfg
}

fn make_harness() -> (
    Rc<RefCell<BotRuntimeState>>,
    MockBotHarness,
    BotPorts,
    BotRuntimeConfig,
) {
    let (runtime, _handle) = BotRuntimeState::new();
    let state = Rc::new(RefCell::new(runtime));
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = make_test_config();
    (state, harness, ports, config)
}

fn make_private_message(chat_id: i64, user_id: i64, text: &str) -> TelegramMessageDto {
    TelegramMessageDto {
        message_id: 500,
        chat: Some(TelegramChatDto {
            id: chat_id,
            chat_type: Some("private".to_string()),
            ..TelegramChatDto::default()
        }),
        from: Some(TelegramUserDto {
            id: user_id,
            ..TelegramUserDto::default()
        }),
        text: Some(text.to_string()),
        ..TelegramMessageDto::default()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Test fixture builder for ChannelSubscriptionState"
)]
fn make_subscription(
    sub_id: &str,
    owner_id: i64,
    chat_id: &str,
    region_id: &str,
    city: &str,
    street: &str,
    house: &str,
    group_key: &str,
) -> ChannelSubscriptionState {
    let region_name = if region_id == "kyiv" {
        "м. Київ"
    } else {
        "Київська область"
    };
    ChannelSubscriptionState {
        subscription_id: sub_id.to_string(),
        owner_user_id: owner_id,
        channel_chat_id: chat_id.to_string(),
        channel_display_name: if chat_id == owner_id.to_string() {
            "Особистий чат".to_string()
        } else {
            format!("Канал {chat_id}")
        },
        region_id: region_id.to_string(),
        city: city.to_string(),
        street: street.to_string(),
        house: house.to_string(),
        address_label: build_address_label_exact(region_name, city, street, house),
        group_key: Some(group_key.to_string()),
        group_label: Some(format!("Черга {}", group_key.trim_start_matches("GPV"))),
        enabled: true,
        notify_on_schedule_changes: true,
        notify_on_outage_info_changes: true,
        created_at_utc: Utc::now() - Duration::hours(2),
        updated_at_utc: Utc::now() - Duration::minutes(10),
        ..ChannelSubscriptionState::default()
    }
}

fn latest_inline_rows(harness: &MockBotHarness) -> Option<(i32, String, Vec<Vec<InlineButton>>)> {
    let calls = harness.telegram.recorded_calls();
    for call in calls.into_iter().rev() {
        match call {
            RecordedTelegramCall::EditInlineKeyboard {
                message_id,
                text,
                rows,
                ..
            } => return Some((message_id, text, rows)),
            RecordedTelegramCall::SendInlineKeyboard { text, rows, .. } => {
                return Some((0, text, rows));
            }
            _ => {}
        }
    }
    None
}

fn find_callback_matching(rows: &[Vec<InlineButton>], prefix: &str) -> Option<String> {
    for row in rows {
        for btn in row {
            if let InlineButton::Callback { data, .. } = btn {
                if data.starts_with(prefix) {
                    return Some(data.clone());
                }
            }
        }
    }
    None
}

fn assert_setup_card(harness: &MockBotHarness, sub: &ChannelSubscriptionState) -> TestResult {
    let calls = harness.telegram.recorded_calls();
    let mut cards = calls.iter().filter_map(|call| match call {
        RecordedTelegramCall::SendInlineKeyboard {
            chat_id,
            text,
            rows,
        } if text.contains("Налаштування графіка") => {
            Some((*chat_id, text, rows))
        }
        _ => None,
    });
    let (target, text, rows) = cards.next().ok_or("missing owner settings card")?;
    assert_eq!(target, sub.owner_user_id);
    assert!(text.contains(&sub.address_label));
    assert!(cards.next().is_none(), "duplicate setup result");
    let payload = build_manage_target_payload(&sub.subscription_id, 0);
    for callback in [
        format!("manage:edit:{payload}"),
        format!("manage:details:{payload}"),
        format!("manage:schedule:{payload}"),
        "manage:menu:0".to_string(),
    ] {
        assert_eq!(find_callback_matching(rows, &callback), Some(callback));
    }
    Ok(())
}

fn make_sample_schedule_json() -> String {
    json!({
        "fact": {
            "today": 1735689600,
            "data": {
                "1735689600": {
                    "GPV1.1": {"1": "yes", "2": "no"},
                    "GPV2.1": {"1": "no", "2": "yes"},
                    "GPV3.2": {"1": "yes", "2": "yes"},
                    "GPV4.1": {"1": "no", "2": "no"}
                }
            }
        }
    })
    .to_string()
}

// ── 1. Commands & Navigation ─────────────────────────────────────────────────

#[tokio::test]
async fn commands_start_menu_help_status_settings_advanced_and_unknown() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 1001_i64;

    // Sibling / unknown commands return Ok(false) without mutating state.
    for cmd in [
        "/admin",
        "/ask",
        "/gpt",
        "/api",
        "/cabinet",
        "/schedaudit",
        "/nonexistent",
    ] {
        let handled = handle_private_command(&state, &ports, &config, uid, uid, cmd, "").await?;
        assert!(!handled, "command {cmd} should not be handled by fsm");
    }

    // /start sends welcome with basic main menu buttons.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/start", "").await?);
    let basic_buttons = build_main_menu_buttons(&state.borrow(), &config, uid);
    assert_eq!(
        basic_buttons.first().map(String::as_str),
        Some(crate::parsing::MAIN_MENU_ADD_BUTTON)
    );

    assert_eq!(
        basic_buttons,
        [
            "➕ Додати адресу",
            "🔢 Знаю свою групу",
            "🤖 GPT-помічник",
            "☰ Ще"
        ]
    );
    // /menu_advanced_on expands menu buttons; /menu_advanced_off collapses back.
    assert!(
        handle_private_command(&state, &ports, &config, uid, uid, "/menu_advanced_on", "").await?
    );
    assert!(state.borrow().is_advanced_menu_enabled(uid));
    assert!(build_main_menu_buttons(&state.borrow(), &config, uid).len() > 4);

    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/help", "").await?);
    let help_text = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .rev()
        .find_map(|c| match c {
            RecordedTelegramCall::SendReplyKeyboard { text, .. } => Some(text),
            _ => None,
        })
        .ok_or("expected help reply keyboard")?;
    assert!(help_text.contains("/status"));
    assert!(help_text.contains("/setgroup"));

    assert!(
        handle_private_command(&state, &ports, &config, uid, uid, "/menu_advanced_off", "").await?
    );
    assert!(!state.borrow().is_advanced_menu_enabled(uid));

    // /status and /sync when user has no subscriptions.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/status", "").await?);
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/sync", "").await?);
    assert!(harness.ops_store.sync_queue.lock().is_empty());

    // Seed one enabled subscription and test /status, /sync, /setgroup, /channels, /manage, /settings, /edit, /cancel.
    let sub = make_subscription(
        "S00001001",
        uid,
        &uid.to_string(),
        "kyiv",
        "",
        "вул. Хрещатик",
        "10",
        "GPV2.1",
    );
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub);

    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/status", "").await?);
    let status_text = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .rev()
        .find_map(|c| match c {
            RecordedTelegramCall::SendText { text, .. } => Some(text),
            _ => None,
        })
        .ok_or("expected status text")?;
    assert!(status_text.contains("Хрещатик"));
    assert!(status_text.contains("2.1"));
    let set_error = |error: Option<String>| {
        state
            .borrow_mut()
            .persistent
            .subscriptions
            .get_mut("S00001001")
            .unwrap()
            .last_sync_error = error;
    };
    for (raw, explanation) in [
        ("obsolete-group: Група 2.1", "Виберіть іншу групу"),
        (
            "Mykolaiv API returned an empty active schedule list.",
            "Джерело тимчасово недоступне",
        ),
        ("<unexpected backend error>", "помилкою"),
    ] {
        set_error(Some(raw.into()));
        assert!(handle_private_command(&state, &ports, &config, uid, uid, "/status", "").await?);
        assert!(matches!(
            harness.telegram.recorded_calls().last(),
            Some(RecordedTelegramCall::SendText { text, .. })
                if text.contains(explanation)
                    && text.contains("⚠️")
                    && !text.contains(raw)
                    && !text.contains("unexpected backend")
        ));
    }
    set_error(None);


    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/sync", "").await?);
    assert_eq!(harness.ops_store.sync_queue.lock().len(), 1);

    // /setgroup with single subscription changes manual group to GPV4.2.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/setgroup", "4.2").await?);
    {
        let s = state.borrow();
        let updated = s
            .persistent
            .subscriptions
            .get("S00001001")
            .ok_or("missing sub")?;
        assert_eq!(updated.manual_group_key.as_deref(), Some("GPV4.2"));
        assert_eq!(updated.group_key.as_deref(), Some("GPV4.2"));
    }

    // /setgroup auto clears manual group back to automatic.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/setgroup", "auto").await?);
    {
        let s = state.borrow();
        let updated = s
            .persistent
            .subscriptions
            .get("S00001001")
            .ok_or("missing sub")?;
        assert!(updated.manual_group_key.is_none());
    }

    // /settings, /channels, /manage all succeed cleanly.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/settings", "").await?);
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/channels", "").await?);
    assert!(!state
        .borrow()
        .data_api_legacy_manage_users
        .contains_key(&uid));
    let (_, text, choices) = latest_inline_rows(&harness).ok_or("missing channel alias")?;
    assert!(text.contains("Хрещатик"));
    assert!(find_callback_matching(&choices, "manage:open:S00001001").is_some());
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/manage", "").await?);

    // /edit <id> starts editing setup session, and /cancel restores manage card.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/edit", "S00001001").await?);
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|sess| sess.editing_subscription_id.as_str()),
        Some("S00001001")
    );
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/cancel", "").await?);
    assert!(state.borrow().persistent.setup_sessions.is_empty());

    // /menu returns cleanly.
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/menu", "").await?);
    Ok(())
}

// ── 2. Full 10-Step Setup Wizard + 25/page House Pagination ──────────────────

#[tokio::test]
async fn setup_wizard_full_10_step_flow_with_house_pagination_and_finalize() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 2002_i64;

    // Configure collector catalogs for kyiv_obl: 3 cities, 2 streets, 30 houses (2 pages of 25+5).
    harness.collector.cities.lock().insert(
        "kyiv_obl".to_string(),
        vec![
            "Буча".to_string(),
            "Ірпінь".to_string(),
            "Вишневе".to_string(),
        ],
    );
    harness.collector.streets.lock().insert(
        "kyiv_obl".to_string(),
        vec!["вул. Шевченка".to_string(), "вул. Соборна".to_string()],
    );
    let houses_30: Vec<String> = (1..=30).map(|n| n.to_string()).collect();
    harness
        .collector
        .houses
        .lock()
        .insert("kyiv_obl".to_string(), houses_30);

    let mut snap = DtekRegionSnapshot {
        success: true,
        schedule_json: make_sample_schedule_json(),
        ..DtekRegionSnapshot::default()
    };
    snap.address_results.insert(
        "setup-address-group".to_string(),
        DtekAddressLookupResult {
            success: true,
            group_key: Some("GPV3.2".to_string()),
            group_label: Some("Черга 3.2".to_string()),
            ..DtekAddressLookupResult::default()
        },
    );
    harness
        .collector
        .snapshots
        .lock()
        .insert("kyiv_obl".to_string(), snap);

    // Step 1: start_setup -> AwaitRegion
    start_setup(&state, &ports, &config, uid, uid, None, None, 0).await?;
    let wizard_mid = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .and_then(|s| s.setup_wizard_message_id)
        .ok_or("wizard message id should be set")?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitRegion)
    );

    // Step 2: pick kyiv_obl -> AwaitRegionMode
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing region keyboard")?;
    let cb_region =
        find_callback_matching(&rows, "setup:region:kyiv_obl").ok_or("missing kyiv_obl btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, wizard_mid, "cb1", &cb_region,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitRegionMode)
    );

    // Step 3: pick mode address -> AwaitCity
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing mode keyboard")?;
    let cb_mode =
        find_callback_matching(&rows, "setup:mode:address").ok_or("missing address mode btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, wizard_mid, "cb2", &cb_mode,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitCity)
    );

    // Step 4: fuzzy search city "Буч" then select setup:city:1 -> AwaitStreet
    let city_msg = make_private_message(uid, uid, "Буч");
    handle_setup_message(&state, &ports, &config, uid, uid, &city_msg).await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing city candidates keyboard")?;
    let cb_city = find_callback_matching(&rows, "setup:city:1").ok_or("missing city btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, wizard_mid, "cb3", &cb_city,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| (s.step, s.city.clone())),
        Some((SetupStep::AwaitStreet, Some("Буча".to_string())))
    );

    // Step 5: fuzzy search street "Шевч" then select setup:street:1 -> AwaitHouse
    let street_msg = make_private_message(uid, uid, "Шевч");
    handle_setup_message(&state, &ports, &config, uid, uid, &street_msg).await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing street candidates keyboard")?;
    let cb_street = find_callback_matching(&rows, "setup:street:1").ok_or("missing street btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, wizard_mid, "cb4", &cb_street,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| (s.step, s.house_candidates.len())),
        Some((SetupStep::AwaitHouse, 30))
    );

    // Step 6: house picker page 0 has 25 house buttons (5 per row) + pagination button for page 1.
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing house page 0 keyboard")?;
    let page0_house_buttons = rows
        .iter()
        .flatten()
        .filter(|b| matches!(b, InlineButton::Callback { data, .. } if data.starts_with("setup:house:")))
        .count();
    assert_eq!(page0_house_buttons, 25);
    let cb_next_page =
        find_callback_matching(&rows, "setup:house_page:1").ok_or("missing house_page:1 btn")?;
    let house_mid = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .and_then(|s| s.house_keyboard_message_id)
        .unwrap_or(wizard_mid);
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        house_mid,
        "cb5",
        &cb_next_page,
    )
    .await?;

    // Page 1 has remaining 5 houses (26..=30). Pick house index 26 (house "26").
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing house page 1 keyboard")?;
    let page1_house_buttons = rows
        .iter()
        .flatten()
        .filter(|b| matches!(b, InlineButton::Callback { data, .. } if data.starts_with("setup:house:")))
        .count();
    assert_eq!(page1_house_buttons, 5);
    let cb_house26 =
        find_callback_matching(&rows, "setup:house:26").ok_or("missing house:26 btn")?;
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        house_mid,
        "cb6",
        &cb_house26,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| (s.step, s.house.clone())),
        Some((SetupStep::AwaitAddressConfirmation, Some("26".to_string())))
    );

    // Step 7: confirm address -> AwaitAddressGroupConfirmation (with detected GPV3.2)
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing confirm keyboard")?;
    let cb_confirm =
        find_callback_matching(&rows, "setup:confirm:ok").ok_or("missing confirm:ok btn")?;
    let cur_mid = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .and_then(|s| s.setup_wizard_message_id)
        .unwrap_or(wizard_mid);
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        cur_mid,
        "cb7",
        &cb_confirm,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| (s.step, s.setup_suggested_group_key.clone())),
        Some((
            SetupStep::AwaitAddressGroupConfirmation,
            "GPV3.2".to_string()
        ))
    );

    // Step 8: choose manual group selection -> AwaitAddressGroupSelection
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing group confirm keyboard")?;
    let cb_manual = find_callback_matching(&rows, "setup:group_confirm:manual")
        .ok_or("missing group_confirm:manual btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, cur_mid, "cb8", &cb_manual,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitAddressGroupSelection)
    );

    // Step 9: select group candidate 2 -> returns to AwaitAddressGroupConfirmation, then confirm ok -> AwaitChannel
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing group selection keyboard")?;
    let cb_group =
        find_callback_matching(&rows, "setup:group_pick:2").ok_or("missing group_pick:2 btn")?;
    handle_setup_callback(&state, &ports, &config, uid, uid, cur_mid, "cb9", &cb_group).await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitAddressGroupConfirmation)
    );
    let (_, _, rows) =
        latest_inline_rows(&harness).ok_or("missing manual group confirm keyboard")?;
    let cb_group_ok = find_callback_matching(&rows, "setup:group_confirm:ok")
        .ok_or("missing group_confirm:ok")?;
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        cur_mid,
        "cb9b",
        &cb_group_ok,
    )
    .await?;
    {
        let s = state.borrow();
        let sess = s
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .ok_or("missing setup session at AwaitChannel")?;
        assert_eq!(sess.step, SetupStep::AwaitChannel);
        assert_eq!(sess.channel_link_code.len(), 6);
    }

    // Step 10: finalize to private chat (`setup:channel:private`)
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing await channel keyboard")?;
    let cb_self = find_callback_matching(&rows, "setup:channel:private")
        .ok_or("missing channel:private btn")?;
    let await_mid = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .and_then(|s| s.setup_wizard_message_id)
        .unwrap_or(cur_mid);
    handle_setup_callback(
        &state, &ports, &config, uid, uid, await_mid, "cb10", &cb_self,
    )
    .await?;

    // Verify subscription persisted, setup session removed, and initial sync queued!
    assert!(state.borrow().persistent.setup_sessions.is_empty());
    assert_eq!(state.borrow().persistent.subscriptions.len(), 1);
    let saved_sub = state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .next()
        .cloned()
        .ok_or("expected saved subscription")?;
    assert_eq!(saved_sub.owner_user_id, uid);
    assert_eq!(saved_sub.channel_chat_id, uid.to_string());
    assert_eq!(saved_sub.region_id, "kyiv_obl");
    assert_eq!(saved_sub.city, "Буча");
    assert_eq!(saved_sub.street, "вул. Шевченка");
    assert_eq!(saved_sub.house, "26");
    assert!(saved_sub.manual_group_key.is_some());
    assert!(saved_sub.notify_on_outage_info_changes && saved_sub.dtek_outage_emergency_only);
    assert_setup_card(&harness, &saved_sub)?;
    assert!(harness.state_store.state.lock().is_some());
    assert_eq!(harness.ops_store.sync_queue.lock().len(), 1);
    Ok(())
}

// ── 3. Stale Setup Revision & Obsolete Message Guard ─────────────────────────

#[tokio::test]
async fn setup_wizard_rejects_stale_revision_and_retires_old_inline_message() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 2003_i64;

    start_setup(&state, &ports, &config, uid, uid, None, None, 0).await?;
    let (_, _, rows_r1) = latest_inline_rows(&harness).ok_or("missing r1 rows")?;
    let cb_kyiv_r1 =
        find_callback_matching(&rows_r1, "setup:region:kyiv|r").ok_or("missing kyiv r1 btn")?;
    let wizard_mid = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .and_then(|s| s.setup_wizard_message_id)
        .ok_or("missing wizard_mid")?;

    // Advance to AwaitRegionMode (increments revision to r2).
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        wizard_mid,
        "ok1",
        &cb_kyiv_r1,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| (s.step, s.setup_view_revision)),
        Some((SetupStep::AwaitRegionMode, 2))
    );

    // Replay stale r1 button -> must be rejected, step remains AwaitRegionMode!
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        wizard_mid,
        "stale_cb",
        &cb_kyiv_r1,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitRegionMode)
    );
    let answered_stale = harness.telegram.recorded_calls().into_iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::AnswerCallback {
                ref callback_id,
                text: Some(ref t),
            } if callback_id == "stale_cb" && (t.contains("неактуальна") || t.contains("застаріла"))
        )
    });
    assert!(
        answered_stale,
        "stale revision callback must be answered with stale notice"
    );

    // Click valid r2 callback from an obsolete message_id -> rejected and inline controls retired.
    let (_, _, rows_r2) = latest_inline_rows(&harness).ok_or("missing r2 rows")?;
    let cb_mode_r2 =
        find_callback_matching(&rows_r2, "setup:mode:address").ok_or("missing mode r2 btn")?;
    let wrong_mid = wizard_mid + 50;
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        wrong_mid,
        "old_msg_cb",
        &cb_mode_r2,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitRegionMode)
    );
    let retired = harness.telegram.recorded_calls().into_iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::RemoveInlineKeyboard { message_id, .. } if message_id == wrong_mid
        )
    });
    assert!(retired, "obsolete setup message controls must be retired");
    Ok(())
}

// ── 4. Quota Limit, Group-Only & All-Groups Setup Flows ──────────────────────

#[tokio::test]
async fn setup_wizard_quota_limit_group_only_and_all_groups_flows() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 2004_i64;
    config.data_api.enabled = true;
    config.data_api.base_url = "https://api.example.com".to_string();
    config.data_api.service_token = "svc-token".to_string();

    // User has reached address quota (3/3).
    harness.data_api.users.lock().insert(
        uid,
        DtekDataApiUser {
            id: uid,
            telegram_id: uid,
            address_limit: 3,
            address_count: 3,
            enabled: true,
            ..DtekDataApiUser::default()
        },
    );

    // Provide a region schedule so group candidates can load.
    let snap = DtekRegionSnapshot {
        success: true,
        schedule_json: make_sample_schedule_json(),
        ..DtekRegionSnapshot::default()
    };
    harness
        .collector
        .snapshots
        .lock()
        .insert("kyiv".to_string(), snap);

    // start_setup stops at quota limit and offers quota:group / quota:allgroups.
    start_setup(&state, &ports, &config, uid, uid, None, None, 0).await?;
    assert!(state.borrow().persistent.setup_sessions.is_empty());
    let (_, quota_text, rows) = latest_inline_rows(&harness).ok_or("missing quota keyboard")?;
    assert!(quota_text.contains("групою"));
    assert!(find_callback_matching(&rows, "quota:group").is_some());
    assert!(find_callback_matching(&rows, "quota:allgroups").is_some());

    // Click quota:allgroups -> picks kyiv -> AwaitChannel -> self finalize -> is_all_groups_subscription = true.
    let quota_mid = 301_i32;
    handle_setup_callback(
        &state,
        &ports,
        &config,
        uid,
        uid,
        quota_mid,
        "q_all",
        "quota:allgroups",
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| (s.group_only_setup, s.step)),
        Some((true, SetupStep::AwaitRegion))
    );

    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing quota region rows")?;
    let cb_kyiv = find_callback_matching(&rows, "setup:region:kyiv").ok_or("missing kyiv btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, quota_mid, "q_r", &cb_kyiv,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitChannel)
    );

    // Back from AwaitChannel in all-groups quota mode returns to AwaitRegion.
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing await channel rows")?;
    let cb_back = find_callback_matching(&rows, "setup:back:").ok_or("missing back btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, quota_mid, "q_b", &cb_back,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&uid.to_string())
            .map(|s| s.step),
        Some(SetupStep::AwaitRegion)
    );

    // Re-pick kyiv and finalize private chat.
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing region rows after back")?;
    let cb_kyiv2 = find_callback_matching(&rows, "setup:region:kyiv").ok_or("missing kyiv btn")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, quota_mid, "q_r2", &cb_kyiv2,
    )
    .await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing channel rows")?;
    let cb_self =
        find_callback_matching(&rows, "setup:channel:private").ok_or("missing channel:private")?;
    handle_setup_callback(
        &state, &ports, &config, uid, uid, quota_mid, "q_fin", &cb_self,
    )
    .await?;

    let saved = state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .next()
        .cloned()
        .ok_or("expected all-groups subscription")?;
    assert!(saved.is_all_groups_subscription);
    assert!(!saved.notify_on_outage_info_changes && !saved.dtek_outage_emergency_only);
    assert_eq!(saved.region_id, "kyiv");
    Ok(())
}

// ── 5. Channel `/link <code>` Flow & Authorization Guards ────────────────────

#[tokio::test]
async fn channel_link_code_owner_forum_topic_and_authorization_guards() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let owner_id = 3001_i64;
    let stranger_id = 3002_i64;
    let group_chat_id = -100_987_654_i64;

    // Seed session in AwaitChannel with code "654321".
    let sess = SetupSessionState {
        user_id: owner_id,
        chat_id: owner_id,
        step: SetupStep::AwaitChannel,
        region_id: Some("kyiv".to_string()),
        street: Some("вул. Хрещатик".to_string()),
        house: Some("1".to_string()),
        setup_manual_group_key: "GPV1.1".to_string(),
        channel_link_code: "654321".to_string(),
        updated_at_utc: Utc::now(),
        ..SetupSessionState::default()
    };
    state
        .borrow_mut()
        .persistent
        .setup_sessions
        .insert(owner_id.to_string(), sess);

    harness.telegram.chats.lock().insert(
        group_chat_id.to_string(),
        TelegramChatInfo {
            success: true,
            chat_id: Some(group_chat_id.to_string()),
            chat_type: Some("supergroup".to_string()),
            title: Some("ОСББ Світло".to_string()),
            username: None,
            is_forum: None,
            error_text: None,
            status_code: Some(200),
        },
    );

    // 1) Stranger attempts /link 654321 -> command is consumed without linking (session stays intact).
    let stranger_msg = TelegramMessageDto {
        message_id: 10,
        chat: Some(TelegramChatDto {
            id: group_chat_id,
            chat_type: Some("supergroup".to_string()),
            title: Some("ОСББ Світло".to_string()),
            ..TelegramChatDto::default()
        }),
        from: Some(TelegramUserDto {
            id: stranger_id,
            ..TelegramUserDto::default()
        }),
        text: Some("/link 654321".to_string()),
        ..TelegramMessageDto::default()
    };
    assert!(handle_channel_link_code(&state, &ports, &config, &stranger_msg).await?);
    assert!(state.borrow().persistent.subscriptions.is_empty());
    assert!(state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&owner_id.to_string()));

    // 2) Owner is only a regular "member" in the supergroup -> rejected with admin-required notice.
    harness.telegram.chat_members.lock().insert(
        (group_chat_id.to_string(), owner_id),
        TelegramChatMemberInfo {
            success: true,
            status: Some("member".to_string()),
            can_manage_topics: None,
            can_pin_messages: None,
            can_post_messages: None,
            error_text: None,
            status_code: Some(200),
        },
    );
    let non_admin_msg = TelegramMessageDto {
        message_id: 11,
        chat: stranger_msg.chat.clone(),
        from: Some(TelegramUserDto {
            id: owner_id,
            ..TelegramUserDto::default()
        }),
        text: Some("/link 654321".to_string()),
        ..TelegramMessageDto::default()
    };
    assert!(handle_channel_link_code(&state, &ports, &config, &non_admin_msg).await?);
    assert!(state.borrow().persistent.subscriptions.is_empty());
    assert!(state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&owner_id.to_string()));

    // 3) Owner promoted to "administrator" in forum topic 77 ("Графік") -> links cleanly!
    harness.telegram.chat_members.lock().insert(
        (group_chat_id.to_string(), owner_id),
        TelegramChatMemberInfo {
            success: true,
            status: Some("administrator".to_string()),
            can_manage_topics: None,
            can_pin_messages: None,
            can_post_messages: None,
            error_text: None,
            status_code: Some(200),
        },
    );
    let admin_topic_msg = TelegramMessageDto {
        message_id: 12,
        chat: stranger_msg.chat.clone(),
        from: Some(TelegramUserDto {
            id: owner_id,
            ..TelegramUserDto::default()
        }),
        message_thread_id: Some(77),
        forum_topic_created: Some(TelegramForumTopicCreatedDto {
            name: Some("Графік".to_string()),
        }),
        text: Some("/link 654321".to_string()),
        ..TelegramMessageDto::default()
    };
    harness.telegram.calls.lock().clear();
    assert!(handle_channel_link_code(&state, &ports, &config, &admin_topic_msg).await?);

    assert!(state.borrow().persistent.setup_sessions.is_empty());
    assert_eq!(state.borrow().persistent.subscriptions.len(), 1);
    let sub = state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .next()
        .cloned()
        .ok_or("expected linked subscription")?;
    assert_eq!(sub.channel_chat_id, group_chat_id.to_string());
    assert_eq!(sub.channel_display_name, "ОСББ Світло");
    assert_eq!(sub.message_thread_id, Some(77));
    assert_eq!(sub.message_thread_name.as_deref(), Some("Графік"));
    assert!(sub.dtek_outage_emergency_only);
    assert_setup_card(&harness, &sub)?;
    // A /link message comes from the public group. All private controls belong to its owner.
    let calls = harness.telegram.recorded_calls();
    assert!(matches!(
        calls.as_slice(),
        [RecordedTelegramCall::SendInlineKeyboard { chat_id, text, .. }]
            if *chat_id == owner_id && text.contains("ОСББ Світло") && text.contains("Графік (77)")
    ));
    assert!(sub
        .post_appearance_settings
        .as_ref()
        .is_some_and(|appearance| !appearance.show_address_line));
    Ok(())
}

#[tokio::test]
async fn editing_address_cannot_duplicate_another_subscription_in_the_same_chat() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 3003;
    let mut original = make_subscription(
        "old",
        uid,
        "3003",
        "kyiv",
        "",
        "вул. Тестова",
        "1",
        "GPV1.1",
    );
    original.selected_line_id = "1".into();
    let mut existing = original.clone();
    existing.subscription_id = "existing".into();
    existing.house = "2".into();
    existing.address_label = "вул. Тестова, 2".into();
    existing.notify_on_schedule_changes = false;
    {
        let mut s = state.borrow_mut();
        s.persistent.subscriptions.insert("old".into(), original);
        s.persistent
            .subscriptions
            .insert("existing".into(), existing);
        s.persistent.setup_sessions.insert(
            uid.to_string(),
            SetupSessionState {
                user_id: uid,
                chat_id: uid,
                editing_subscription_id: "old".into(),
                region_id: Some("kyiv".into()),
                street: Some("вул. Тестова".into()),
                house: Some("2".into()),
                setup_line_id: "1".into(),
                ..Default::default()
            },
        );
    }
    super::setup_wizard::apply_edited_address(&state, &ports, &config, uid, None).await?;
    let s = state.borrow();
    let subs = &s.persistent.subscriptions;
    assert_eq!(subs.len(), 2);
    assert_eq!(subs["old"].house, "1");
    assert!(!subs["existing"].notify_on_schedule_changes);
    assert!(s.persistent.setup_sessions.is_empty());
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(
            call, RecordedTelegramCall::SendInlineKeyboard { text, .. }
                if text.contains("Цей графік уже є в цьому чаті")
        )));
    Ok(())
}

#[tokio::test]
async fn reselecting_an_address_keeps_existing_preferences_and_honors_the_first_choice(
) -> TestResult {
    use crate::fsm::setup_wizard::finalize_subscription;
    use dtek_core::models::SetupWebAppPreferences;

    let (state, harness, ports, config) = make_harness();
    let uid = 3003;
    let private = TelegramMessageDto {
        sender_chat: Some(TelegramChatDto {
            id: uid,
            chat_type: Some("private".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // Explicit "all" overrides the emergency-only default. Re-opening setup for the same
    // destination must not replace saved preferences with the defaults of a new form.
    for emergency_only in [false, true] {
        harness.telegram.calls.lock().clear();
        let session = SetupSessionState {
            user_id: uid,
            chat_id: uid,
            step: SetupStep::AwaitChannel,
            region_id: Some("kyiv".to_owned()),
            street: Some("вул. Хрещатик".to_owned()),
            house: Some("1".to_owned()),
            setup_suggested_group_key: "GPV1.1".to_owned(),
            web_app_preferences: Some(SetupWebAppPreferences {
                destination: "private".into(),
                notify_on_outage_info_changes: true,
                dtek_outage_emergency_only: Some(emergency_only),
                ..Default::default()
            }),
            ..Default::default()
        };
        state
            .borrow_mut()
            .persistent
            .setup_sessions
            .insert(uid.to_string(), session);
        assert!(
            finalize_subscription(&state, &ports, &config, uid, &private, false, true, None)
                .await?
        );
        let s = state.borrow();
        assert_eq!(s.persistent.subscriptions.len(), 1);
        let sub = s
            .persistent
            .subscriptions
            .values()
            .next()
            .ok_or("missing subscription")?;
        assert!(sub.notify_on_outage_info_changes);
        assert!(!sub.dtek_outage_emergency_only);
        assert_setup_card(&harness, sub)?;
    }
    Ok(())
}

#[tokio::test]
async fn paused_shared_address_shows_its_warning_on_the_card_without_starting_a_sync() -> TestResult
{
    use crate::fsm::setup_wizard::finalize_subscription;
    use dtek_core::models::DtekDataApiSubscription;

    let (state, harness, ports, mut config) = make_harness();
    let uid = 3004;
    config.data_api.enabled = true;
    config.data_api.base_url = "https://api.example.com".into();
    config.data_api.service_token = "test".into();
    harness.data_api.subscriptions.lock().insert(
        uid,
        vec![DtekDataApiSubscription {
            id: 71,
            source_id: "dtek-kyiv".into(),
            street: "Хрещатик".into(),
            building: "1".into(),
            enabled: false,
            ..Default::default()
        }],
    );
    let mut session = SetupSessionState {
        user_id: uid,
        chat_id: -1001,
        step: SetupStep::AwaitChannel,
        region_id: Some("kyiv".to_owned()),
        street: Some("Хрещатик".to_owned()),
        house: Some("1".to_owned()),
        binding_shared_address_id: 71,
        setup_suggested_group_key: "GPV1.1".to_owned(),
        ..Default::default()
    };
    let private = TelegramMessageDto {
        sender_chat: Some(TelegramChatDto {
            id: uid,
            chat_type: Some("private".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    state
        .borrow_mut()
        .persistent
        .setup_sessions
        .insert(uid.to_string(), session.clone());
    assert!(
        !finalize_subscription(&state, &ports, &config, uid, &private, false, true, None).await?
    );
    assert!(harness.telegram.recorded_calls().is_empty());
    session.chat_id = uid;
    state
        .borrow_mut()
        .persistent
        .setup_sessions
        .insert(uid.to_string(), session);
    assert!(
        finalize_subscription(&state, &ports, &config, uid, &private, false, true, None).await?
    );
    let (_, text, _) = latest_inline_rows(&harness).ok_or("missing address card")?;
    assert!(text.contains("Адреса на паузі для всіх чатів"));
    assert!(harness.ops_store.sync_queue.lock().is_empty());
    let s = state.borrow();
    let sub = s
        .persistent
        .subscriptions
        .values()
        .next()
        .ok_or("missing subscription")?;
    assert_setup_card(&harness, sub)
}

// ── 6. Manage Callbacks, Fingerprint Freshness, Reminders, Confirm Expiry ────

#[tokio::test]
async fn manage_group_buttons_accept_whole_queues_only_in_chernivtsi() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 4003;
    config
        .bot
        .region_sources
        .insert("chernivtsi".into(), "https://example.com/schedule".into());
    harness.collector.snapshots.lock().insert(
        "chernivtsi".into(),
        DtekRegionSnapshot {
            success: true,
            schedule_json: json!({"fact":{"data":{"1735689600":{"GPV12":{"1":"yes"}}}}})
                .to_string(),
            ..Default::default()
        },
    );
    for (id, region, current, invalid) in [
        ("S1", "chernivtsi", "GPV1", "GPV1.1"),
        ("S2", "kyiv", "GPV1.1", "GPV12"),
    ] {
        let mut sub = make_subscription(id, uid, "-10042", region, "", "", "", current);
        sub.manual_group_key = Some(current.into());
        let wrong = manage_group_pick_callback(&sub, invalid, 0);
        state
            .borrow_mut()
            .persistent
            .subscriptions
            .insert(id.into(), sub);
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, "invalid", &wrong).await?;
        assert_eq!(
            state.borrow().persistent.subscriptions[id]
                .manual_group_key
                .as_deref(),
            Some(current)
        );
    }
    let change = "manage:group_change:S1|0";
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, "change", change).await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing queue picker")?;
    let pick = find_callback_matching(&rows, "manage:gp:S1|GPV12|").ok_or("missing queue 12")?;
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, "pick", &pick).await?;
    assert_eq!(
        state.borrow().persistent.subscriptions["S1"]
            .manual_group_key
            .as_deref(),
        Some("GPV12")
    );
    Ok(())
}

#[tokio::test]
async fn manage_callbacks_toggles_reminders_group_pick_and_stale_fingerprint() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 4001_i64;
    let sub = make_subscription(
        "S40000001",
        uid,
        &uid.to_string(),
        "kyiv",
        "",
        "вул. Саксаганського",
        "12",
        "GPV2.1",
    );
    let sub_id = sub.subscription_id.clone();
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub_id.clone(), sub.clone());

    // Capture a fresh toggle callback (`enabled: true -> false`) and apply it.
    let toggle_off_cb = manage_state_callback(&sub, "toggle", false, 0);
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 50, "m1", &toggle_off_cb).await?;
    assert!(
        !state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .ok_or("missing sub")?
            .enabled
    );

    // Replaying the OLD toggle_off_cb now has a STALE fingerprint -> must NOT re-mutate!
    let prev_updated = state
        .borrow()
        .persistent
        .subscriptions
        .get(&sub_id)
        .ok_or("missing sub")?
        .updated_at_utc;
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        50,
        "m_stale",
        &toggle_off_cb,
    )
    .await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .ok_or("missing sub")?
            .updated_at_utc,
        prev_updated
    );
    let stale_refreshed = harness.telegram.recorded_calls().into_iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::EditInlineKeyboard { ref text, .. }
                | RecordedTelegramCall::SendInlineKeyboard { ref text, .. }
                if text.contains("Картка вже змінилася")
        )
    });
    assert!(stale_refreshed);

    // Fresh reminder callbacks: 15 -> 30 -> 0.
    for mins in [15, 30, 0] {
        let current = state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .cloned()
            .ok_or("missing sub")?;
        let cb = manage_reminder_callback(&current, mins, 0);
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 50, "m_rem", &cb).await?;
        assert_eq!(
            state
                .borrow()
                .persistent
                .subscriptions
                .get(&sub_id)
                .ok_or("missing sub")?
                .reminder_minutes,
            mins
        );
    }

    // Group pick (`GPV4.1`) updates manual_group_key and group_key.
    let current = state
        .borrow()
        .persistent
        .subscriptions
        .get(&sub_id)
        .cloned()
        .ok_or("missing sub")?;
    let pick_cb = manage_group_pick_callback(&current, "GPV4.1", 0);
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 50, "m_gp", &pick_cb).await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .and_then(|s| s.manual_group_key.as_deref()),
        Some("GPV4.1")
    );

    // Expired delete_ok confirmation (>600s old) must be rejected without deleting!
    let current = state
        .borrow()
        .persistent
        .subscriptions
        .get(&sub_id)
        .cloned()
        .ok_or("missing sub")?;
    let expired_del_cb = manage_confirmation_callback(
        &current,
        "delete_ok",
        0,
        Utc::now() - Duration::seconds(700),
    );
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        50,
        "m_del_exp",
        &expired_del_cb,
    )
    .await?;
    assert!(state
        .borrow()
        .persistent
        .subscriptions
        .contains_key(&sub_id));

    // Fresh delete_ok confirmation deletes the subscription!
    let fresh_del_cb = manage_confirmation_callback(&current, "delete_ok", 0, Utc::now());
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        50,
        "m_del_ok",
        &fresh_del_cb,
    )
    .await?;
    assert!(!state
        .borrow()
        .persistent
        .subscriptions
        .contains_key(&sub_id));
    Ok(())
}

// ── 7. Post Appearance Toggles, Presets, Quiet Hours, History & Day Preview ──

#[tokio::test]
async fn appearance_builder_link_opens_the_studio_without_changing_the_settings_button(
) -> TestResult {
    for authenticated in [true, false] {
        let (state, harness, ports, mut config) = make_harness();
        config.bot.setup_web_app_enabled = true;
        config.bot.setup_web_app_authentication_enabled = authenticated;
        let uid = 4077;
        let mut row = make_subscription("S4077", uid, "4077", "dnipro", "", "", "", "GPV18.1");
        row.address_label = "Дніпропетровська обл., Група 18.1".into();
        row.manual_group_key = row.group_key.clone();
        row.group_label = Some("Група 18.1".into());
        state
            .borrow_mut()
            .persistent
            .subscriptions
            .insert(row.subscription_id.clone(), row);

        for (action, builder) in [
            ("manage:open:S4077|0", false),
            ("manage:appearance:S4077|0", true),
        ] {
            dispatch_manage_cb(&state, &ports, &config, uid, uid, 77, "display", action).await?;
            let (_, text, rows) =
                latest_inline_rows(&harness).ok_or("missing settings keyboard")?;
            if builder {
                let preview = text.split_once("<pre>").ok_or("missing caption preview")?.1;
                assert_eq!(preview.matches("Група 18.1").count(), 1);
                assert!(preview.contains("Дніпропетровська обл.\n"));
                assert!(rows.iter().all(|buttons| buttons.len() <= 2));
                assert!(rows.iter().flatten().any(|button| matches!(button,
                    InlineButton::Callback { text, .. } if text.ends_with("Відступи")
                )));
            }
            let rows = if authenticated {
                rows
            } else {
                let cb =
                    find_callback_matching(&rows, "manage:aw:").ok_or("missing legacy callback")?;
                dispatch_manage_cb(&state, &ports, &config, uid, uid, 77, "open", &cb).await?;
                latest_inline_rows(&harness)
                    .ok_or("missing legacy button")?
                    .2
            };
            let url = rows
                .iter()
                .flatten()
                .find_map(|button| match button {
                    InlineButton::WebApp { url, .. } => Some(url),
                    _ => None,
                })
                .ok_or("missing web app link")?;
            let link = url::Url::parse(url)?;
            assert!(link.path().ends_with("post-settings.html"));
            assert!(link
                .query_pairs()
                .any(|(key, value)| key == "subscriptionId" && value == "S4077"));
            assert_eq!(
                link.query_pairs()
                    .any(|(key, value)| key == "builder" && value == "1"),
                builder
            );
            assert!(link.fragment().is_some_and(|frag| frag.contains("launch=")));
        }
    }
    Ok(())
}

#[tokio::test]
async fn manage_appearance_toggles_presets_quiet_hours_and_history() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 4002_i64;

    // Pure check: quiet hours changes must NOT count as visual post-appearance changes!
    let mut pa_a = PostAppearanceSettings::default();
    let pa_b = PostAppearanceSettings {
        quiet_hours_enabled: true,
        quiet_hours_start: 23,
        quiet_hours_end: 6,
        ..PostAppearanceSettings::default()
    };
    assert!(!has_post_appearance_changed(Some(&pa_a), Some(&pa_b)));
    pa_a.image_template_id = "dark".to_string();
    assert!(has_post_appearance_changed(Some(&pa_a), Some(&pa_b)));

    let mut sub = make_subscription(
        "S40000002",
        uid,
        &uid.to_string(),
        "kyiv",
        "",
        "вул. Січових Стрільців",
        "5",
        "GPV1.1",
    );
    sub.post_appearance_settings = Some(pa_b);
    sub.change_history.push(SubscriptionChangeHistoryItem {
        timestamp_utc: Utc::now() - Duration::minutes(5),
        schedule_changed: true,
        summary: "Оновлено слот 14:00-16:00".to_string(),
        ..SubscriptionChangeHistoryItem::default()
    });
    sub.day_messages.insert(
        "1735689600".to_string(),
        DayMessageState {
            day_epoch: 1735689600,
            message_id: 777,
            content_hash: "HASH1".to_string(),
            schedule_slots_summary: "08:00-12:00".to_string(),
            image_template_identity: "standard".to_string(),
            ..DayMessageState::default()
        },
    );
    let sub_id = sub.subscription_id.clone();
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub_id.clone(), sub.clone());

    // Toggle `w` (show_weekday: true -> false).
    let toggle_wd_cb = manage_appearance_toggle_callback(&sub, "w", false, 0);
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 60, "ap1", &toggle_wd_cb).await?;
    assert!(
        !state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .and_then(|s| s.post_appearance_settings.as_ref())
            .ok_or("missing appearance")?
            .show_weekday
    );

    // Apply `imgdark` image template preset.
    let current = state
        .borrow()
        .persistent
        .subscriptions
        .get(&sub_id)
        .cloned()
        .ok_or("missing sub")?;
    let dark_cb = manage_appearance_preset_callback(&current, "imgdark", 0);
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 60, "ap2", &dark_cb).await?;
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .and_then(|s| s.post_appearance_settings.as_ref())
            .map(|p| p.image_template_id.as_str()),
        Some("dark")
    );

    // Apply `rst` (reset to defaults) — MUST preserve quiet_hours_enabled/start/end!
    let current = state
        .borrow()
        .persistent
        .subscriptions
        .get(&sub_id)
        .cloned()
        .ok_or("missing sub")?;
    let rst_cb = manage_appearance_preset_callback(&current, "rst", 0);
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 60, "ap3", &rst_cb).await?;
    {
        let s = state.borrow();
        let pa = s
            .persistent
            .subscriptions
            .get(&sub_id)
            .and_then(|sub| sub.post_appearance_settings.as_ref())
            .ok_or("missing appearance after reset")?;
        assert_eq!(pa.image_template_id, "standard");
        assert!(pa.show_weekday);
        assert!(pa.quiet_hours_enabled);
        assert_eq!(pa.quiet_hours_start, 23);
        assert_eq!(pa.quiet_hours_end, 6);
    }

    // History, Service Info, Show Day & Send Day callbacks all succeed.
    let target = build_manage_target_payload(&sub_id, 0);
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        60,
        "h1",
        &format!("manage:history:{target}"),
    )
    .await?;
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        60,
        "s1",
        &format!("manage:service:{target}"),
    )
    .await?;
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        60,
        "sd1",
        &format!("manage:show_day:{target}|1735689600"),
    )
    .await?;
    let sent_before = harness.telegram.recorded_calls().len();
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        60,
        "sd2",
        &format!("manage:send_day:{target}|1735689600"),
    )
    .await?;
    assert!(harness.telegram.recorded_calls().len() > sent_before);
    Ok(())
}

// ── 8. Mini-App-Aware Poll Timeout ───────────────────────────────────────────

#[tokio::test]
async fn webapp_poll_timeout_adapts_to_active_catalog_and_appearance_launches() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    config.bot.setup_web_app_enabled = true;
    config.bot.setup_web_app_authentication_enabled = true;
    config.bot.telegram_get_updates_timeout_seconds = 30;

    // Idle -> configured 30s.
    assert_eq!(
        get_mini_app_aware_poll_timeout(&state, &ports, &config).await?,
        30
    );

    // Active catalog WebApp form -> drops to 2s.
    let sess = SetupSessionState {
        user_id: 5001,
        chat_id: 5001,
        step: SetupStep::AwaitRegion,
        setup_web_app_launch_id: TelegramWebAppLaunchToken::new_launch_id(),
        updated_at_utc: Utc::now(),
        ..SetupSessionState::default()
    };
    state
        .borrow_mut()
        .persistent
        .setup_sessions
        .insert("5001".to_string(), sess);
    assert_eq!(
        get_mini_app_aware_poll_timeout(&state, &ports, &config).await?,
        2
    );

    // Clear catalog session -> back to 30s.
    state.borrow_mut().persistent.setup_sessions.clear();
    assert_eq!(
        get_mini_app_aware_poll_timeout(&state, &ports, &config).await?,
        30
    );

    // Active post-appearance launch -> drops to 2s.
    harness.ops_store.post_launches.lock().insert(
        (5001, "S5001".to_string()),
        crate::ports::PostAppearanceLaunchRow {
            id: TelegramWebAppLaunchToken::new_launch_id(),
            user_id: 5001,
            subscription_id: "S5001".to_string(),
            fingerprint: "FP".to_string(),
            expires_at_utc: Utc::now() + Duration::minutes(10),
            message_id: Some(90),
            consumed: false,
            canceled: false,
        },
    );
    assert_eq!(
        get_mini_app_aware_poll_timeout(&state, &ports, &config).await?,
        2
    );

    // When WebApp disabled -> always returns configured timeout.
    config.bot.setup_web_app_enabled = false;
    assert_eq!(
        get_mini_app_aware_poll_timeout(&state, &ports, &config).await?,
        30
    );
    Ok(())
}

// ── 9. WebApp Inbox: Catalog Setup Private Finalize & Receipt Deduplication ──

#[tokio::test]
async fn webapp_inbox_catalog_setup_private_finalize_and_receipt_dedup() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 6001_i64;
    config.bot.setup_web_app_enabled = true;
    config.bot.setup_web_app_authentication_enabled = true;

    // Start WebApp setup -> issues launch_id on setup session.
    start_setup(&state, &ports, &config, uid, uid, None, None, 0).await?;
    let launch_id = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .map(|s| s.setup_web_app_launch_id.clone())
        .filter(|id| !id.is_empty())
        .ok_or("expected setup_web_app_launch_id")?;

    let now = Utc::now();
    let launch_token =
        TelegramWebAppLaunchToken::issue(&config.bot.bot_token, uid, None, now, Some(&launch_id))?;
    let identity =
        TelegramWebAppLaunchToken::try_validate(Some(&launch_token), &config.bot.bot_token, now)
            .ok_or("failed to validate freshly issued launch token")?;

    let payload_json = json!({
        "type": "addressSelection",
        "launchId": launch_id,
        "launchToken": launch_token,
        "regionId": "kyiv",
        "street": "вул. Ярославів Вал",
        "house": "15",
        "addressConfirmed": true,
        "groupConfirmed": true,
        "groupKey": "GPV3.1",
        "groupSelectionMode": "auto",
        "setupPreferences": {
            "destination": "private",
            "notifyOnScheduleChanges": true,
            "notifyOnOutageInfoChanges": true,
            "dtekOutageEmergencyOnly": true,
            "reminderMinutes": 15,
            "deleteOldMessageOnScheduleUpdate": true
        }
    })
    .to_string();

    let row = WebAppSubmissionRow {
        user_id: uid,
        launch_id: identity.launch_id.clone(),
        scope: TelegramWebAppLaunchToken::CATALOG_SCOPE.to_string(),
        subscription_id: String::new(),
        payload_json: payload_json.clone(),
        expires_at_utc: identity.expires_at_utc,
    };
    harness.ops_store.pending_webapp.lock().push(row.clone());

    let processed = process_pending_webapp_submissions(&state, &ports, &config).await?;
    assert_eq!(processed, 1);

    // Subscription auto-finalized to private chat with preferences applied!
    assert!(state.borrow().persistent.setup_sessions.is_empty());
    assert_eq!(state.borrow().persistent.subscriptions.len(), 1);
    let sub = state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .next()
        .cloned()
        .ok_or("expected private subscription")?;
    assert_eq!(sub.channel_chat_id, uid.to_string());
    assert_eq!(sub.street, "вул. Ярославів Вал");
    assert_eq!(sub.house, "15");
    assert_eq!(sub.group_key.as_deref(), Some("GPV3.1"));
    assert_eq!(sub.reminder_minutes, 15);
    assert!(sub.dtek_outage_emergency_only);
    assert!(sub.delete_old_message_on_schedule_update);
    assert!(harness
        .ops_store
        .completed_webapp
        .lock()
        .iter()
        .any(|(u, lid, ok, _)| *u == uid && lid == &identity.launch_id && *ok));

    // Replay exact same submission -> receipt deduplication succeeds without duplicating subscription!
    harness.ops_store.completed_webapp.lock().clear();
    harness.ops_store.pending_webapp.lock().push(row);
    let processed_replay = process_pending_webapp_submissions(&state, &ports, &config).await?;
    assert_eq!(processed_replay, 1);
    assert_eq!(state.borrow().persistent.subscriptions.len(), 1);
    assert_setup_card(&harness, &sub)?;
    assert_eq!(harness.ops_store.sync_queue.lock().len(), 1);
    assert!(!harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(call, RecordedTelegramCall::SendReplyKeyboard { .. })));
    assert!(harness
        .ops_store
        .completed_webapp
        .lock()
        .iter()
        .any(|(_, _, ok, msg)| *ok && msg.contains("уже прийнято")));
    Ok(())
}

// ── 10. WebApp Inbox: Subscription Settings & Invalid HTML Rejection ─────────

#[tokio::test]
async fn webapp_inbox_subscription_settings_apply_and_invalid_html_rejection() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 6002_i64;
    config.bot.setup_web_app_enabled = true;
    config.bot.setup_web_app_authentication_enabled = true;

    let mut sub = make_subscription(
        "S60000002",
        uid,
        &uid.to_string(),
        "kyiv",
        "",
        "вул. Рейтарська",
        "8",
        "GPV2.1",
    );
    sub.day_messages.insert(
        "1735689600".to_string(),
        DayMessageState {
            day_epoch: 1735689600,
            message_id: 901,
            content_hash: "H1".to_string(),
            image_template_identity: "standard".to_string(),
            ..DayMessageState::default()
        },
    );
    let sub_id = sub.subscription_id.clone();
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub_id.clone(), sub.clone());

    // Prepare & activate launch capability.
    let launch = prepare_post_appearance_launch(
        &state,
        &ports,
        &config,
        &config.bot.setup_web_app_url,
        &sub,
    )
    .await?;
    activate_post_appearance_launch(&ports, &config, &launch, Some(444)).await?;

    let token_from_url = launch
        .url
        .split('#')
        .nth(1)
        .and_then(|frag| frag.split('&').find_map(|p| p.strip_prefix("launch=")))
        .ok_or("missing launch token in fragment")?;

    // First try submitting forbidden `<script>` custom HTML -> rejected without mutating subscription!
    let bad_payload = json!({
        "type": "subscriptionSettings",
        "launchId": launch.identity.launch_id,
        "launchToken": token_from_url,
        "subscriptionId": sub_id,
        "settings": {
            "imageTemplateId": "custom",
            "customImageTemplateHtml": "<div><script>alert(1)</script></div>",
            "showDateLine": true
        },
        "preferences": {
            "enabled": true,
            "notifyOnScheduleChanges": true,
            "notifyOnOutageInfoChanges": true,
            "dtekOutageEmergencyOnly": false,
            "notifyOnRestorationTimeChanges": true,
            "reminderMinutes": 15,
            "deleteOldMessageOnScheduleUpdate": false
        }
    })
    .to_string();
    harness
        .ops_store
        .pending_webapp
        .lock()
        .push(WebAppSubmissionRow {
            user_id: uid,
            launch_id: launch.identity.launch_id.clone(),
            scope: TelegramWebAppLaunchToken::SUBSCRIPTION_SCOPE.to_string(),
            subscription_id: sub_id.clone(),
            payload_json: bad_payload,
            expires_at_utc: launch.identity.expires_at_utc,
        });
    assert_eq!(
        process_pending_webapp_submissions(&state, &ports, &config).await?,
        1
    );
    assert!(harness
        .ops_store
        .completed_webapp
        .lock()
        .iter()
        .any(|(_, _, ok, _)| !*ok));
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .ok_or("missing sub")?
            .reminder_minutes,
        0
    );

    // Now submit valid subscriptionSettings payload -> applies, consumes launch, queues refresh!
    harness.ops_store.completed_webapp.lock().clear();
    let good_payload = json!({
        "type": "subscriptionSettings",
        "launchId": launch.identity.launch_id,
        "launchToken": token_from_url,
        "subscriptionId": sub_id,
        "settings": {
            "imageTemplateId": "dark",
            "showDateLine": true,
            "showWeekday": false,
            "quietHoursEnabled": true,
            "quietHoursStart": 23,
            "quietHoursEnd": 7
        },
        "preferences": {
            "enabled": true,
            "notifyOnScheduleChanges": false,
            "notifyOnOutageInfoChanges": true,
            "dtekOutageEmergencyOnly": true,
            "notifyOnRestorationTimeChanges": true,
            "reminderMinutes": 30,
            "deleteOldMessageOnScheduleUpdate": true
        }
    })
    .to_string();
    harness
        .ops_store
        .pending_webapp
        .lock()
        .push(WebAppSubmissionRow {
            user_id: uid,
            launch_id: launch.identity.launch_id.clone(),
            scope: TelegramWebAppLaunchToken::SUBSCRIPTION_SCOPE.to_string(),
            subscription_id: sub_id.clone(),
            payload_json: good_payload,
            expires_at_utc: launch.identity.expires_at_utc,
        });
    assert_eq!(
        process_pending_webapp_submissions(&state, &ports, &config).await?,
        1
    );
    assert!(harness
        .ops_store
        .completed_webapp
        .lock()
        .iter()
        .any(|(_, _, ok, _)| *ok));
    {
        let s = state.borrow();
        let updated = s
            .persistent
            .subscriptions
            .get(&sub_id)
            .ok_or("missing sub")?;
        assert!(!updated.notify_on_schedule_changes);
        assert!(updated.dtek_outage_emergency_only);
        assert_eq!(updated.reminder_minutes, 30);
        let pa = updated
            .post_appearance_settings
            .as_ref()
            .ok_or("missing pa")?;
        assert_eq!(pa.image_template_id, "dark");
        assert!(pa.quiet_hours_enabled);
    }
    assert!(harness
        .ops_store
        .sync_queue
        .lock()
        .iter()
        .any(|j| j.kind == TEMPLATE_EDITOR_SYNC_KIND));
    Ok(())
}

#[tokio::test]
async fn quiet_hours_webapp_updates_chat_sound_immediately_without_refreshing_posts() -> TestResult
{
    use super::post_appearance::{handle_post_appearance_webapp_data, PostAppearanceWebAppUpdate};

    let (mut runtime, handle) = BotRuntimeState::new();
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = make_test_config();
    let uid = 8123;
    let chat = "-1008123";
    let mut sub = make_subscription("S8123", uid, chat, "kyiv", "", "Вулиця", "1", "GPV1.1");
    sub.day_messages.insert(
        "day".into(),
        DayMessageState {
            message_id: 67,
            ..Default::default()
        },
    );
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_address_line: false,
        show_date_line: false,
        header_text: Some("ОСББ".into()),
        ..Default::default()
    });
    let mut topic = sub.clone();
    topic.subscription_id = "S8124".into();
    topic.message_thread_id = Some(2);
    topic.post_appearance_settings = Some(PostAppearanceSettings {
        quiet_hours_enabled: true,
        quiet_hours_start: 6,
        quiet_hours_end: 8,
        ..Default::default()
    });
    for row in [sub, topic] {
        runtime
            .persistent
            .subscriptions
            .insert(row.subscription_id.clone(), row);
    }
    runtime.publish_snapshot();
    let state = Rc::new(RefCell::new(runtime));
    let at = |hour| {
        chrono::DateTime::parse_from_rfc3339(&format!("2026-06-01T{hour:02}:00:00+03:00"))
            .unwrap()
            .to_utc()
    };
    assert!(!handle.is_quiet_chat(chat, at(13)));
    let update = PostAppearanceWebAppUpdate::from_json_value(&json!({
        "quietHoursEnabled": true,
        "quietHoursRanges": [
            {"start": 22, "end": 7}, {"start": 13, "end": 15}, {"start": 15, "end": 16}
        ]
    }))
    .ok_or("quiet hours")?;
    assert!(
        handle_post_appearance_webapp_data(&state, &ports, &config, uid, uid, "S8123", update)
            .await?
    );
    for h in 0..24 {
        assert_eq!(
            handle.is_quiet_chat(chat, at(h)),
            !(8..22).contains(&h) || (13..16).contains(&h)
        );
    }
    assert!(!handle.is_quiet_chat("-1008124", at(13)));
    assert_eq!(
        super::schedule_view::quiet_hours_label(&state.borrow(), chat).as_deref(),
        Some("13:00–16:00, 22:00–08:00")
    );
    assert!(harness.ops_store.sync_queue.lock().is_empty());
    {
        let mut s = state.borrow_mut();
        let live = s
            .persistent
            .subscriptions
            .get_mut("S8123")
            .ok_or("subscription")?;
        let settings = live.post_appearance_settings.as_mut().ok_or("settings")?;
        assert!(!settings.show_address_line && !settings.show_date_line);
        assert_eq!(settings.header_text.as_deref(), Some("ОСББ"));
        settings
            .quiet_hours_ranges
            .push(QuietHoursRange { start: 8, end: 22 });
        assert_eq!(
            super::schedule_view::quiet_hours_label(&s, chat).as_deref(),
            Some("цілодобово")
        );
        s.persistent
            .subscriptions
            .get_mut("S8123")
            .ok_or("subscription")?
            .enabled = false;
        s.publish_snapshot();
    }
    assert!(!handle.is_quiet_chat(chat, at(13)));
    assert!(handle.is_quiet_chat(chat, at(6)));
    assert_eq!(
        super::schedule_view::quiet_hours_label(&state.borrow(), chat).as_deref(),
        Some("06:00–08:00")
    );
    Ok(())
}

// ── 11. WebApp Inbox: Template Editor 24h Grants (`quiet`, `quiet-refresh`, `announce`) ──

#[tokio::test]
async fn webapp_inbox_template_editor_grants_and_delivery_modes() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 6003_i64;
    config.bot.setup_web_app_enabled = true;

    let mut sub = make_subscription(
        "S60000003",
        uid,
        &uid.to_string(),
        "kyiv",
        "",
        "вул. Володимирська",
        "20",
        "GPV1.1",
    );
    sub.day_messages.insert(
        "1735689600".to_string(),
        DayMessageState {
            day_epoch: 1735689600,
            message_id: 801,
            content_hash: "DAYHASH".to_string(),
            image_template_identity: "standard".to_string(),
            ..DayMessageState::default()
        },
    );
    let sub_id = sub.subscription_id.clone();
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub_id.clone(), sub.clone());

    let grant = issue_template_editor_grant(&state, &ports, &config, &sub)
        .await
        .ok_or("expected template editor grant")?;
    let grant_hash = sha256_upper(grant.as_bytes());
    let exp = Utc::now() + Duration::hours(12);

    // 1) Unknown/expired grant hash -> rejected with EXPIRED_TEMPLATE_EDITOR_NOTICE.
    harness
        .ops_store
        .pending_webapp
        .lock()
        .push(WebAppSubmissionRow {
            user_id: uid,
            launch_id: "te_bad".to_string(),
            scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
            subscription_id: sub_id.clone(),
            payload_json: json!({
                "type": "templateEditorApply",
                "grantHash": "DEAD0000",
                "subscriptionId": sub_id,
                "imageTemplateId": "dark",
                "delivery": "quiet"
            })
            .to_string(),
            expires_at_utc: exp,
        });
    assert_eq!(
        process_pending_webapp_submissions(&state, &ports, &config).await?,
        1
    );
    assert!(harness
        .ops_store
        .completed_webapp
        .lock()
        .iter()
        .any(|(_, lid, ok, msg)| lid == "te_bad" && !*ok && msg == EXPIRED_TEMPLATE_EDITOR_NOTICE));

    // 2) `quiet` mode -> updates template & stamps day.image_template_identity WITHOUT queuing sync!
    harness.ops_store.completed_webapp.lock().clear();
    harness
        .ops_store
        .pending_webapp
        .lock()
        .push(WebAppSubmissionRow {
            user_id: uid,
            launch_id: "te_quiet".to_string(),
            scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
            subscription_id: sub_id.clone(),
            payload_json: json!({
                "type": "templateEditorApply",
                "grantHash": grant_hash,
                "subscriptionId": sub_id,
                "imageTemplateId": "dark",
                "delivery": "quiet"
            })
            .to_string(),
            expires_at_utc: exp,
        });
    assert_eq!(
        process_pending_webapp_submissions(&state, &ports, &config).await?,
        1
    );
    assert!(harness.ops_store.sync_queue.lock().is_empty());
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .get(&sub_id)
            .and_then(|s| s.day_messages.get("1735689600"))
            .map(|d| d.image_template_identity.as_str()),
        Some("dark")
    );

    // 3) `quiet-refresh` mode -> updates template, stamps identity, queues `template_quiet` job.
    harness
        .ops_store
        .pending_webapp
        .lock()
        .push(WebAppSubmissionRow {
            user_id: uid,
            launch_id: "te_qref".to_string(),
            scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
            subscription_id: sub_id.clone(),
            payload_json: json!({
                "type": "templateEditorApply",
                "grantHash": grant_hash,
                "subscriptionId": sub_id,
                "imageTemplateId": "contrast",
                "delivery": "quiet-refresh"
            })
            .to_string(),
            expires_at_utc: exp,
        });
    assert_eq!(
        process_pending_webapp_submissions(&state, &ports, &config).await?,
        1
    );
    assert!(harness
        .ops_store
        .sync_queue
        .lock()
        .iter()
        .any(|j| j.kind == TEMPLATE_EDITOR_QUIET_REFRESH_KIND));

    // 4) `announce` mode -> queues `template` job.
    harness.ops_store.sync_queue.lock().clear();
    harness
        .ops_store
        .pending_webapp
        .lock()
        .push(WebAppSubmissionRow {
            user_id: uid,
            launch_id: "te_ann".to_string(),
            scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
            subscription_id: sub_id.clone(),
            payload_json: json!({
                "type": "templateEditorApply",
                "grantHash": grant_hash,
                "subscriptionId": sub_id,
                "imageTemplateId": "minimal",
                "delivery": "announce"
            })
            .to_string(),
            expires_at_utc: exp,
        });
    assert_eq!(
        process_pending_webapp_submissions(&state, &ports, &config).await?,
        1
    );
    assert!(harness
        .ops_store
        .sync_queue
        .lock()
        .iter()
        .any(|j| j.kind == TEMPLATE_EDITOR_SYNC_KIND));
    Ok(())
}

// ── 12. Inline `message.web_app_data` Routing ────────────────────────────────

#[tokio::test]
async fn handle_webapp_data_message_routes_post_appearance_and_setup() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 7001_i64;
    config.bot.setup_web_app_enabled = true;

    let sub = make_subscription(
        "S70000001",
        uid,
        &uid.to_string(),
        "kyiv",
        "",
        "вул. Басейна",
        "4",
        "GPV1.1",
    );
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub);

    // Blank data returns Ok(false).
    assert!(!handle_webapp_data_message(&state, &ports, &config, uid, uid, 10, "   ").await?);

    // Unsigned legacy postAppearanceSettings MUST be rejected when WebApp authentication is enabled!
    let pa_json = json!({
        "type": "postAppearanceSettings",
        "subscriptionId": "S70000001",
        "settings": {
            "imageTemplateId": "bolt",
            "showDateLine": true
        }
    })
    .to_string();
    assert!(handle_webapp_data_message(&state, &ports, &config, uid, uid, 11, &pa_json).await?);
    assert!(state
        .borrow()
        .persistent
        .subscriptions
        .get("S70000001")
        .and_then(|s| s.post_appearance_settings.as_ref())
        .is_none());

    // When WebApp authentication is explicitly disabled (legacy unauthenticated mode), it applies.
    config.bot.setup_web_app_authentication_enabled = false;
    assert!(handle_webapp_data_message(&state, &ports, &config, uid, uid, 11, &pa_json).await?);
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .get("S70000001")
            .and_then(|s| s.post_appearance_settings.as_ref())
            .map(|p| p.image_template_id.as_str()),
        Some("bolt")
    );
    assert!(harness.telegram.recorded_calls().into_iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::DeleteMessage { message_id: 11, .. }
        )
    }));

    // Setup WebApp payload without active session prompts user to run /setup.
    assert!(
        handle_webapp_data_message(
            &state,
            &ports,
            &config,
            uid,
            uid,
            12,
            r#"{"type":"addressSelection","regionId":"kyiv"}"#
        )
        .await?
    );
    let prompted = harness.telegram.recorded_calls().into_iter().any(
        |c| matches!(c, RecordedTelegramCall::SendText { ref text, .. } if text.contains("/setup")),
    );
    assert!(prompted);
    Ok(())
}

#[tokio::test]
async fn webapp_json_parsers_reject_duplicate_keys_and_excessive_depth() -> TestResult {
    use crate::fsm::post_appearance::try_parse_post_appearance_webapp_data;
    use crate::fsm::template_editor::{
        apply_queued_template_editor, validate_template_editor_submission,
    };
    use dtek_core::auth::TelegramWebAppLaunchIdentity;

    // 1. Duplicate keys rejected by `parse_json_unique_keys` and `try_parse_post_appearance_webapp_data`.
    let dup_pa = r#"{"type":"postAppearanceSettings","subscriptionId":"S1","subscriptionId":"S2","settings":{"imageTemplateId":"bolt"}}"#;
    assert!(crate::fsm::webapp::parse_json_unique_keys(dup_pa).is_err());
    assert!(try_parse_post_appearance_webapp_data(dup_pa).is_none());

    // 2. Depth 12 accepted; depth 13 rejected.
    let ok_depth_12 = format!("{}1{}", "{\"a\":".repeat(12), "}".repeat(12));
    let bad_depth_13 = format!("{}1{}", "{\"a\":".repeat(13), "}".repeat(13));
    assert!(crate::fsm::webapp::parse_json_unique_keys(&ok_depth_12).is_ok());
    assert!(crate::fsm::webapp::parse_json_unique_keys(&bad_depth_13).is_err());

    // 3. Duplicate `grantHash` rejected by `validate_template_editor_submission` and `apply_queued_template_editor`.
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = make_test_config();
    let (runtime, _handle) = BotRuntimeState::new();
    let state = Rc::new(RefCell::new(runtime));
    let now = Utc::now();
    let dup_te = r#"{"type":"templateEditorApply","grantHash":"a","grantHash":"b","subscriptionId":"S1","imageTemplateId":"bolt"}"#;
    let sub_row = WebAppSubmissionRow {
        user_id: 100,
        launch_id: "l1".to_string(),
        scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
        subscription_id: "S1".to_string(),
        payload_json: dup_te.to_string(),
        expires_at_utc: now + Duration::minutes(10),
    };
    assert!(
        validate_template_editor_submission(&ports, &config, &sub_row, now)
            .await?
            .is_none()
    );

    let identity = TelegramWebAppLaunchIdentity {
        user_id: 100,
        scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
        subscription_id: "S1".to_string(),
        expires_at_utc: now + Duration::minutes(10),
        launch_id: "l1".to_string(),
    };
    let (applied, _msg) =
        apply_queued_template_editor(&state, &ports, &config, &identity, dup_te).await?;
    assert!(!applied);
    drop(harness);
    Ok(())
}

#[tokio::test]
async fn data_api_setup_handles_pending_and_building_not_found_without_phantom_subscription(
) -> TestResult {
    use async_trait::async_trait;
    use dtek_core::models::{
        DtekDataApiBootstrapRequest, DtekDataApiBootstrapStatus, DtekDataApiBotMetadata,
        DtekDataApiBuildingsPage, DtekDataApiImportRequest, DtekDataApiImportResult,
        DtekDataApiRegionSchedule, DtekDataApiSettlementsPage, DtekDataApiStreetWatch,
        DtekDataApiStreetsPage, DtekDataApiSubscription, DtekDataApiSubscriptionCreate,
        DtekDataApiSubscriptionCreateResult, DtekDataApiSubscriptionUpdate,
        DtekDataApiSubscriptionsPage, DtekDataApiTelegramStatusResult, DtekDataApiUser,
        DtekDataApiUserProfile, TelegramChatDto, TelegramMessageDto,
    };
    use parking_lot::Mutex;
    use std::sync::Arc;

    use crate::error::{BotLogicError, BotResult};
    use crate::fsm::setup_wizard::{apply_edited_address, finalize_subscription};
    use crate::ports::{DataApiChangeCursor, DataApiChangePage, DataApiPort};

    #[derive(Clone)]
    enum CreateBehavior {
        Pending,
        BuildingNotFound,
    }

    struct StagingReproDataApi {
        behavior: Mutex<CreateBehavior>,
        users_present: Mutex<bool>,
        get_user_calls: Mutex<usize>,
        ensure_user_calls: Mutex<usize>,
        created_labels: Mutex<Vec<String>>,
        street_watches: Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait]
    impl DataApiPort for StagingReproDataApi {
        async fn get_bot_metadata(&self) -> BotResult<DtekDataApiBotMetadata> {
            Ok(DtekDataApiBotMetadata::default())
        }
        async fn get_bootstrap(&self) -> BotResult<DtekDataApiBootstrapStatus> {
            Ok(DtekDataApiBootstrapStatus::default())
        }
        async fn submit_bootstrap(
            &self,
            _request: &DtekDataApiBootstrapRequest,
        ) -> BotResult<DtekDataApiBootstrapStatus> {
            Ok(DtekDataApiBootstrapStatus::default())
        }
        async fn get_user(&self, telegram_id: i64) -> BotResult<DtekDataApiUser> {
            *self.get_user_calls.lock() += 1;
            if *self.users_present.lock() {
                Ok(DtekDataApiUser {
                    id: telegram_id,
                    telegram_id,
                    address_limit: 5,
                    enabled: true,
                    ..DtekDataApiUser::default()
                })
            } else {
                Err(BotLogicError::DataApi {
                    classification: "not_found".to_string(),
                    status_code: Some(404),
                    retry_after_secs: None,
                    message: "not found".to_string(),
                })
            }
        }
        async fn ensure_user(
            &self,
            telegram_id: i64,
            _profile: Option<&DtekDataApiUserProfile>,
        ) -> BotResult<DtekDataApiUser> {
            *self.ensure_user_calls.lock() += 1;
            *self.users_present.lock() = true;
            Ok(DtekDataApiUser {
                id: telegram_id,
                telegram_id,
                address_limit: 5,
                enabled: true,
                ..DtekDataApiUser::default()
            })
        }
        async fn get_subscriptions(
            &self,
            _telegram_id: i64,
            _offset: i32,
            _limit: i32,
        ) -> BotResult<DtekDataApiSubscriptionsPage> {
            Ok(DtekDataApiSubscriptionsPage::default())
        }
        async fn get_subscription(
            &self,
            _telegram_id: i64,
            subscription_id: i64,
        ) -> BotResult<DtekDataApiSubscription> {
            Ok(DtekDataApiSubscription {
                id: subscription_id,
                user_subscription_id: subscription_id,
                source_id: "dtek-kyiv".to_string(),
                settlement: String::new(),
                street: "вул. Інша".to_string(),
                building: "99".to_string(),
                enabled: true,
                ..DtekDataApiSubscription::default()
            })
        }
        async fn create_subscription(
            &self,
            _telegram_id: i64,
            request: &DtekDataApiSubscriptionCreate,
        ) -> BotResult<DtekDataApiSubscriptionCreateResult> {
            self.created_labels.lock().push(request.label.clone());
            match self.behavior.lock().clone() {
                CreateBehavior::Pending => Ok(DtekDataApiSubscriptionCreateResult {
                    pending: true,
                    subscription: None,
                }),
                CreateBehavior::BuildingNotFound => Err(BotLogicError::DataApi {
                    classification: "building_not_found".to_string(),
                    status_code: Some(404),
                    retry_after_secs: None,
                    message: "DTEK data API request failed (building_not_found).".to_string(),
                }),
            }
        }
        async fn update_subscription(
            &self,
            _telegram_id: i64,
            _subscription_id: i64,
            _request: &DtekDataApiSubscriptionUpdate,
        ) -> BotResult<DtekDataApiSubscription> {
            Ok(DtekDataApiSubscription::default())
        }
        async fn delete_subscription(
            &self,
            _telegram_id: i64,
            _subscription_id: i64,
        ) -> BotResult<()> {
            Ok(())
        }
        async fn import_subscriptions(
            &self,
            _telegram_id: i64,
            _request: &DtekDataApiImportRequest,
        ) -> BotResult<DtekDataApiImportResult> {
            Ok(DtekDataApiImportResult::default())
        }
        async fn report_telegram_status(
            &self,
            _telegram_id: i64,
            _blocked: bool,
        ) -> BotResult<DtekDataApiTelegramStatusResult> {
            Ok(DtekDataApiTelegramStatusResult::default())
        }
        async fn get_region(&self, _source_id: &str) -> BotResult<DtekDataApiRegionSchedule> {
            Ok(DtekDataApiRegionSchedule::default())
        }
        async fn get_settlements(
            &self,
            _source_id: &str,
            _query: Option<&str>,
            _offset: i32,
            _limit: i32,
        ) -> BotResult<DtekDataApiSettlementsPage> {
            Ok(DtekDataApiSettlementsPage::default())
        }
        async fn get_streets(
            &self,
            _source_id: &str,
            _settlement: &str,
            _query: Option<&str>,
            _offset: i32,
            _limit: i32,
        ) -> BotResult<DtekDataApiStreetsPage> {
            Ok(DtekDataApiStreetsPage::default())
        }
        async fn get_buildings(
            &self,
            _source_id: &str,
            _settlement: &str,
            _street: &str,
            _query: Option<&str>,
            _offset: i32,
            _limit: i32,
        ) -> BotResult<DtekDataApiBuildingsPage> {
            Ok(DtekDataApiBuildingsPage::default())
        }
        async fn create_street_watch(
            &self,
            source_id: &str,
            settlement: &str,
            street: &str,
        ) -> BotResult<DtekDataApiStreetWatch> {
            self.street_watches.lock().push((
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
            ));
            Ok(DtekDataApiStreetWatch::default())
        }
        async fn get_telegram_changes(
            &self,
            _cursor: Option<&DataApiChangeCursor>,
        ) -> BotResult<DataApiChangePage> {
            Ok(DataApiChangePage::default())
        }
    }

    let api = Arc::new(StagingReproDataApi {
        behavior: Mutex::new(CreateBehavior::Pending),
        users_present: Mutex::new(true),
        get_user_calls: Mutex::new(0),
        ensure_user_calls: Mutex::new(0),
        created_labels: Mutex::new(Vec::new()),
        street_watches: Mutex::new(Vec::new()),
    });

    let harness = MockBotHarness::new();
    let mut ports = harness.ports();
    ports.data_api = Some(Arc::clone(&api) as Arc<dyn DataApiPort>);
    let mut config = make_test_config();
    config.data_api.enabled = true;
    config.data_api.base_url = "https://power-api.example".to_string();
    config.data_api.service_token = "dtek_service_test_token".to_string();
    let (runtime, _handle) = BotRuntimeState::new();
    let state = Rc::new(RefCell::new(runtime));

    let uid = 671_212_134_i64;
    let session = SetupSessionState {
        user_id: uid,
        chat_id: uid,
        step: SetupStep::AwaitChannel,
        region_id: Some("kyiv".to_string()),
        city: Some(String::new()),
        street: Some("вул. Вишиваного Василя".to_string()),
        house: Some("5".to_string()),
        setup_suggested_group_key: "GPV56.1".to_string(),
        ..SetupSessionState::default()
    };
    state
        .borrow_mut()
        .persistent
        .setup_sessions
        .insert(uid.to_string(), session);

    let private_msg = TelegramMessageDto {
        sender_chat: Some(TelegramChatDto {
            id: uid,
            chat_type: Some("private".to_string()),
            ..TelegramChatDto::default()
        }),
        ..TelegramMessageDto::default()
    };

    // Case A: HTTP 202 pending MUST call create_street_watch, return false, send friendly pending text,
    // send label="", skip ensure_user when user already exists, and NEVER create a phantom local subscription!
    let ok = finalize_subscription(
        &state,
        &ports,
        &config,
        uid,
        &private_msg,
        false,
        true,
        None,
    )
    .await?;
    assert!(!ok);
    assert!(state.borrow().persistent.subscriptions.is_empty());
    assert_eq!(*api.get_user_calls.lock(), 1);
    assert_eq!(*api.ensure_user_calls.lock(), 0);
    assert_eq!(*api.created_labels.lock(), vec![String::new()]);
    assert_eq!(
        *api.street_watches.lock(),
        vec![(
            "dtek-kyiv".to_string(),
            String::new(),
            "вул. Вишиваного Василя".to_string()
        )]
    );
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { text, .. }
            if text == "Завантажуємо будинки цієї вулиці. Повторіть збереження за хвилину; адресу ще не додано."
    )));

    // Case B: HTTP 404 building_not_found MUST send friendly Ukrainian message (NEVER raw Display string!).
    harness.telegram.calls.lock().clear();
    *api.behavior.lock() = CreateBehavior::BuildingNotFound;
    *api.users_present.lock() = false;
    let ok2 = finalize_subscription(
        &state,
        &ports,
        &config,
        uid,
        &private_msg,
        false,
        true,
        None,
    )
    .await?;
    assert!(!ok2);
    assert!(state.borrow().persistent.subscriptions.is_empty());
    assert_eq!(*api.ensure_user_calls.lock(), 1);
    let sent_texts: Vec<String> = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .filter_map(|c| match c {
            RecordedTelegramCall::SendText { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(sent_texts
        .iter()
        .any(|t| t == "Будинку немає в останньому збереженому списку цієї вулиці."));
    assert!(!sent_texts
        .iter()
        .any(|t| t.contains("data api error") || t.contains("building_not_found")));

    // Case C: apply_edited_address ALSO formats building_not_found via data_api_failure_text!
    harness.telegram.calls.lock().clear();
    state.borrow_mut().persistent.subscriptions.insert(
        "S_EDIT_1".to_string(),
        ChannelSubscriptionState {
            subscription_id: "S_EDIT_1".to_string(),
            owner_user_id: uid,
            channel_chat_id: uid.to_string(),
            region_id: "kyiv".to_string(),
            street: "вул. Стара".to_string(),
            house: "1".to_string(),
            enabled: true,
            ..ChannelSubscriptionState::default()
        },
    );
    if let Some(sess) = state
        .borrow_mut()
        .persistent
        .setup_sessions
        .get_mut(&uid.to_string())
    {
        sess.editing_subscription_id = "S_EDIT_1".to_string();
    }
    apply_edited_address(&state, &ports, &config, uid, None).await?;
    let edit_texts: Vec<String> = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .filter_map(|c| match c {
            RecordedTelegramCall::SendInlineKeyboard { text, .. }
            | RecordedTelegramCall::SendText { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(edit_texts
        .iter()
        .any(|t| t.contains("Будинку немає в останньому збереженому списку цієї вулиці.")));
    assert!(!edit_texts
        .iter()
        .any(|t| t.contains("data api error") || t.contains("building_not_found")));

    // Case D: binding_shared_address_id mismatch rejects without creating subscription.
    harness.telegram.calls.lock().clear();
    if let Some(sess) = state
        .borrow_mut()
        .persistent
        .setup_sessions
        .get_mut(&uid.to_string())
    {
        sess.editing_subscription_id.clear();
        sess.binding_shared_address_id = 77;
    }
    let ok_mismatch = finalize_subscription(
        &state,
        &ports,
        &config,
        uid,
        &private_msg,
        false,
        true,
        None,
    )
    .await?;
    assert!(!ok_mismatch);
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { text, .. }
            if text == "Сервіс тимчасово недоступний. Повторіть спробу пізніше."
    )));
    Ok(())
}

#[tokio::test]
async fn data_api_catalog_loading_enforces_limit_100_pending_unconfirmed_labels_and_exact_keys(
) -> TestResult {
    use async_trait::async_trait;
    use dtek_core::models::{
        DtekDataApiBootstrapRequest, DtekDataApiBootstrapStatus, DtekDataApiBotMetadata,
        DtekDataApiBuildingsPage, DtekDataApiImportRequest, DtekDataApiImportResult,
        DtekDataApiRegionSchedule, DtekDataApiSettlementsPage, DtekDataApiStreetWatch,
        DtekDataApiStreetsPage, DtekDataApiSubscription, DtekDataApiSubscriptionCreate,
        DtekDataApiSubscriptionCreateResult, DtekDataApiSubscriptionUpdate,
        DtekDataApiSubscriptionsPage, DtekDataApiTelegramStatusResult, DtekDataApiUser,
        DtekDataApiUserProfile,
    };
    use parking_lot::Mutex;
    use std::sync::Arc;

    use crate::error::{BotLogicError, BotResult};
    use crate::fsm::helpers::resolve_data_api_catalog_value;
    use crate::ports::{DataApiChangeCursor, DataApiChangePage, DataApiPort};

    // 1. Exact supplier-key preservation & no compact_match confusion.
    let raw_catalog = vec![
        " 10/1 ".to_string(),
        "101".to_string(),
        "вул. Шевченка".to_string(),
    ];
    assert_eq!(
        resolve_data_api_catalog_value(&raw_catalog, " 10/1 ").as_deref(),
        Some(" 10/1 ")
    );
    assert_eq!(
        resolve_data_api_catalog_value(&raw_catalog, "10/1").as_deref(),
        Some(" 10/1 ")
    );
    assert_eq!(
        resolve_data_api_catalog_value(&["101".to_string()], "10/1"),
        None
    );

    // 2. Live catalog loading via DataApiPort checks limit <= 100, pending, and unconfirmed labels.
    struct CatalogCheckDataApi {
        pending_buildings: Mutex<bool>,
        observed_limits: Mutex<Vec<i32>>,
        watches: Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait]
    impl DataApiPort for CatalogCheckDataApi {
        async fn get_bot_metadata(&self) -> BotResult<DtekDataApiBotMetadata> {
            Ok(DtekDataApiBotMetadata::default())
        }
        async fn get_bootstrap(&self) -> BotResult<DtekDataApiBootstrapStatus> {
            Ok(DtekDataApiBootstrapStatus::default())
        }
        async fn submit_bootstrap(
            &self,
            _request: &DtekDataApiBootstrapRequest,
        ) -> BotResult<DtekDataApiBootstrapStatus> {
            Ok(DtekDataApiBootstrapStatus::default())
        }
        async fn get_user(&self, telegram_id: i64) -> BotResult<DtekDataApiUser> {
            Ok(DtekDataApiUser {
                id: telegram_id,
                telegram_id,
                address_limit: 5,
                enabled: true,
                ..DtekDataApiUser::default()
            })
        }
        async fn ensure_user(
            &self,
            telegram_id: i64,
            _profile: Option<&DtekDataApiUserProfile>,
        ) -> BotResult<DtekDataApiUser> {
            self.get_user(telegram_id).await
        }
        async fn get_subscriptions(
            &self,
            _telegram_id: i64,
            _offset: i32,
            _limit: i32,
        ) -> BotResult<DtekDataApiSubscriptionsPage> {
            Ok(DtekDataApiSubscriptionsPage::default())
        }
        async fn get_subscription(
            &self,
            _telegram_id: i64,
            _subscription_id: i64,
        ) -> BotResult<DtekDataApiSubscription> {
            Ok(DtekDataApiSubscription::default())
        }
        async fn create_subscription(
            &self,
            _telegram_id: i64,
            _request: &DtekDataApiSubscriptionCreate,
        ) -> BotResult<DtekDataApiSubscriptionCreateResult> {
            Ok(DtekDataApiSubscriptionCreateResult::default())
        }
        async fn update_subscription(
            &self,
            _telegram_id: i64,
            _subscription_id: i64,
            _request: &DtekDataApiSubscriptionUpdate,
        ) -> BotResult<DtekDataApiSubscription> {
            Ok(DtekDataApiSubscription::default())
        }
        async fn delete_subscription(
            &self,
            _telegram_id: i64,
            _subscription_id: i64,
        ) -> BotResult<()> {
            Ok(())
        }
        async fn import_subscriptions(
            &self,
            _telegram_id: i64,
            _request: &DtekDataApiImportRequest,
        ) -> BotResult<DtekDataApiImportResult> {
            Ok(DtekDataApiImportResult::default())
        }
        async fn report_telegram_status(
            &self,
            _telegram_id: i64,
            _blocked: bool,
        ) -> BotResult<DtekDataApiTelegramStatusResult> {
            Ok(DtekDataApiTelegramStatusResult::default())
        }
        async fn get_region(&self, _source_id: &str) -> BotResult<DtekDataApiRegionSchedule> {
            Ok(DtekDataApiRegionSchedule::default())
        }
        async fn get_settlements(
            &self,
            source_id: &str,
            _query: Option<&str>,
            _offset: i32,
            limit: i32,
        ) -> BotResult<DtekDataApiSettlementsPage> {
            self.observed_limits.lock().push(limit);
            if !(1..=100).contains(&limit) {
                return Err(BotLogicError::InvalidInput("limit out of range".into()));
            }
            Ok(DtekDataApiSettlementsPage {
                source_id: source_id.to_string(),
                settlements: vec!["м. Буча".to_string()],
                total: 1,
                required: true,
                ..DtekDataApiSettlementsPage::default()
            })
        }
        async fn get_streets(
            &self,
            source_id: &str,
            settlement: &str,
            _query: Option<&str>,
            _offset: i32,
            limit: i32,
        ) -> BotResult<DtekDataApiStreetsPage> {
            self.observed_limits.lock().push(limit);
            if !(1..=100).contains(&limit) {
                return Err(BotLogicError::InvalidInput("limit out of range".into()));
            }
            Ok(DtekDataApiStreetsPage {
                source_id: source_id.to_string(),
                settlement: settlement.to_string(),
                streets: vec!["вул. Вишиваного".to_string()],
                total: 1,
                ..DtekDataApiStreetsPage::default()
            })
        }
        async fn get_buildings(
            &self,
            source_id: &str,
            settlement: &str,
            street: &str,
            _query: Option<&str>,
            _offset: i32,
            limit: i32,
        ) -> BotResult<DtekDataApiBuildingsPage> {
            self.observed_limits.lock().push(limit);
            if !(1..=100).contains(&limit) {
                return Err(BotLogicError::InvalidInput("limit out of range".into()));
            }
            if *self.pending_buildings.lock() {
                return Ok(DtekDataApiBuildingsPage {
                    source_id: source_id.to_string(),
                    settlement: settlement.to_string(),
                    street: street.to_string(),
                    pending: true,
                    ..DtekDataApiBuildingsPage::default()
                });
            }
            Ok(DtekDataApiBuildingsPage {
                source_id: source_id.to_string(),
                settlement: settlement.to_string(),
                street: street.to_string(),
                buildings: vec!["2".to_string(), "1".to_string()],
                unconfirmed_buildings: vec!["2".to_string()],
                total: 2,
                ..DtekDataApiBuildingsPage::default()
            })
        }
        async fn create_street_watch(
            &self,
            source_id: &str,
            settlement: &str,
            street: &str,
        ) -> BotResult<DtekDataApiStreetWatch> {
            self.watches.lock().push((
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
            ));
            Ok(DtekDataApiStreetWatch::default())
        }
        async fn get_telegram_changes(
            &self,
            _cursor: Option<&DataApiChangeCursor>,
        ) -> BotResult<DataApiChangePage> {
            Ok(DataApiChangePage::default())
        }
    }

    let api = Arc::new(CatalogCheckDataApi {
        pending_buildings: Mutex::new(true),
        observed_limits: Mutex::new(Vec::new()),
        watches: Mutex::new(Vec::new()),
    });

    let harness = MockBotHarness::new();
    let mut ports = harness.ports();
    ports.data_api = Some(Arc::clone(&api) as Arc<dyn DataApiPort>);
    let mut config = make_test_config();
    config.data_api.enabled = true;
    config.data_api.base_url = "https://power-api.example".to_string();
    config.data_api.service_token = "dtek_service_test_token".to_string();
    let (runtime, _handle) = BotRuntimeState::new();
    let state = Rc::new(RefCell::new(runtime));

    let uid = 900_123_i64;
    state.borrow_mut().persistent.setup_sessions.insert(
        uid.to_string(),
        SetupSessionState {
            user_id: uid,
            chat_id: uid,
            step: SetupStep::AwaitStreet,
            region_id: Some("kyiv".to_string()),
            city: Some(String::new()),
            ..SetupSessionState::default()
        },
    );

    // Trigger street selection while buildings are pending -> must request street watch & show pending message.
    let street_msg = dtek_core::models::TelegramMessageDto {
        text: Some("вул. Вишиваного".to_string()),
        ..dtek_core::models::TelegramMessageDto::default()
    };
    assert!(handle_setup_message(&state, &ports, &config, uid, uid, &street_msg).await?);
    assert!(api.observed_limits.lock().iter().all(|&l| l == 100));
    assert_eq!(api.watches.lock().len(), 1);
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendInlineKeyboard { text, .. }
            | RecordedTelegramCall::SendText { text, .. }
            if text.contains("Завантажуємо будинки цієї вулиці. Повторіть вибір за хвилину.")
    )));

    // Now buildings arrive with "2" marked unconfirmed -> house_catalog has NO duplicate "2",
    // and button text labels "2 (резервний довідник)" while house_candidates keeps raw "2".
    harness.telegram.calls.lock().clear();
    *api.pending_buildings.lock() = false;
    let retry_msg = dtek_core::models::TelegramMessageDto {
        text: Some(" ".to_string()),
        ..dtek_core::models::TelegramMessageDto::default()
    };
    assert!(handle_setup_message(&state, &ports, &config, uid, uid, &retry_msg).await?);
    let sess = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .cloned()
        .ok_or("missing session")?;
    assert_eq!(sess.house_catalog, vec!["1".to_string(), "2".to_string()]);
    assert_eq!(
        sess.house_candidates,
        vec!["1".to_string(), "2".to_string()]
    );
    let has_backup_label = harness.telegram.recorded_calls().iter().any(|c| {
        match c {
        RecordedTelegramCall::SendInlineKeyboard { rows, .. }
        | RecordedTelegramCall::EditInlineKeyboard { rows, .. } => rows.iter().flatten().any(|b| {
            matches!(b, InlineButton::Callback { text, .. } if text == "2 (резервний довідник)")
        }),
        _ => false,
    }
    });
    assert!(
        has_backup_label,
        "expected backup directory label for unconfirmed house"
    );
    Ok(())
}

#[test]
fn is_setup_street_missing_allows_group_only_finalization_with_data_api_enabled() {
    let (_state, _harness, ports, mut cfg) = make_harness();
    cfg.data_api.enabled = true;
    cfg.data_api.base_url = "https://api.example.test".to_string();
    cfg.data_api.service_token = "tok".to_string();

    // Group-only / all-groups setup in kyiv_obl has empty street and empty house:
    // street MUST be reported missing so finalization treats it as a group-only subscription.
    let group_only_sess = SetupSessionState {
        region_id: Some("kyiv_obl".to_string()),
        city: Some("м. Бровари".to_string()),
        street: Some(String::new()),
        house: None,
        ..SetupSessionState::default()
    };
    assert!(super::helpers::is_setup_street_missing(
        &ports,
        &cfg,
        &group_only_sess
    ));

    // Optional-street settlement with house chosen or explicit empty street in catalog -> NOT missing.
    let no_street_with_house = SetupSessionState {
        region_id: Some("kyiv_obl".to_string()),
        city: Some("с. Тестове".to_string()),
        street: Some(String::new()),
        house: Some("12".to_string()),
        ..SetupSessionState::default()
    };
    assert!(!super::helpers::is_setup_street_missing(
        &ports,
        &cfg,
        &no_street_with_house
    ));

    let no_street_from_catalog = SetupSessionState {
        region_id: Some("kyiv_obl".to_string()),
        city: Some("с. Тестове".to_string()),
        street: Some(String::new()),
        street_catalog: vec![String::new()],
        ..SetupSessionState::default()
    };
    assert!(!super::helpers::is_setup_street_missing(
        &ports,
        &cfg,
        &no_street_from_catalog
    ));
}

#[tokio::test]
async fn community_forum_group_cannot_be_bound_via_link_or_forward() -> TestResult {
    use crate::fsm::setup_wizard::{finalize_subscription, handle_channel_link_code};
    use crate::ports::CommunityForumConfig;

    let (state, harness, ports, config) = make_harness();
    let community_chat_id = -100_999_888_777_i64;
    let uid = 5050_i64;

    *harness.ops_store.community_forum_config.lock() = Some(CommunityForumConfig {
        chat_id: community_chat_id.to_string(),
        chat_title: Some("DTEK Community".to_string()),
        updates_thread_id: 3,
        problems_thread_id: 4,
        suggestions_thread_id: 5,
        chat_thread_id: 6,
        configured_by_user_id: uid,
        updated_at_utc: Utc::now(),
    });

    // Even if the user is a supergroup administrator, binding the community forum group must be blocked.
    let community_chat_info = TelegramChatInfo {
        success: true,
        chat_id: Some(community_chat_id.to_string()),
        title: Some("DTEK Community".to_string()),
        chat_type: Some("supergroup".to_string()),
        username: Some("dtek_community_test".to_string()),
        is_forum: Some(true),
        error_text: None,
        status_code: Some(200),
    };
    harness
        .telegram
        .chats
        .lock()
        .insert(community_chat_id.to_string(), community_chat_info.clone());
    harness
        .telegram
        .chats
        .lock()
        .insert("@dtek_community_test".to_string(), community_chat_info);
    harness.telegram.chat_members.lock().insert(
        (community_chat_id.to_string(), uid),
        TelegramChatMemberInfo {
            success: true,
            status: Some("administrator".to_string()),
            can_manage_topics: Some(true),
            can_pin_messages: Some(true),
            can_post_messages: None,
            error_text: None,
            status_code: Some(200),
        },
    );
    harness.telegram.chat_members.lock().insert(
        (
            community_chat_id.to_string(),
            harness
                .telegram
                .bot_user_id
                .load(std::sync::atomic::Ordering::SeqCst),
        ),
        TelegramChatMemberInfo {
            success: true,
            status: Some("administrator".to_string()),
            can_manage_topics: Some(true),
            can_pin_messages: Some(true),
            can_post_messages: None,
            error_text: None,
            status_code: Some(200),
        },
    );

    state.borrow_mut().persistent.setup_sessions.insert(
        uid.to_string(),
        SetupSessionState {
            user_id: uid,
            chat_id: uid,
            step: SetupStep::AwaitChannel,
            region_id: Some("kyiv".to_string()),
            group_only_setup: true,
            setup_manual_group_key: "GPV1.1".to_string(),
            channel_link_code: "987654".to_string(),
            updated_at_utc: Utc::now(),
            ..SetupSessionState::default()
        },
    );

    // 1. Posting `/link 987654` in a topic of the community forum group is silently ignored.
    let link_msg = TelegramMessageDto {
        message_id: 77,
        message_thread_id: Some(6),
        from: Some(TelegramUserDto {
            id: uid,
            ..TelegramUserDto::default()
        }),
        chat: Some(TelegramChatDto {
            id: community_chat_id,
            chat_type: Some("supergroup".to_string()),
            title: Some("DTEK Community".to_string()),
            is_forum: Some(true),
            ..TelegramChatDto::default()
        }),
        text: Some("/link 987654".to_string()),
        ..TelegramMessageDto::default()
    };
    let handled = handle_channel_link_code(&state, &ports, &config, &link_msg).await?;
    assert!(handled);
    assert!(state.borrow().persistent.subscriptions.is_empty());
    assert!(
        harness.telegram.recorded_calls().is_empty(),
        "community group /link must not send any confirmation or binding message"
    );

    // 2. Direct finalization against the community forum group is also rejected even for a group admin.
    let direct_msg = TelegramMessageDto {
        message_id: 78,
        from: Some(TelegramUserDto {
            id: uid,
            ..TelegramUserDto::default()
        }),
        chat: Some(TelegramChatDto {
            id: uid,
            chat_type: Some("private".to_string()),
            ..TelegramChatDto::default()
        }),
        forward_from_chat: Some(TelegramChatDto {
            id: community_chat_id,
            chat_type: Some("supergroup".to_string()),
            title: Some("DTEK Community".to_string()),
            is_forum: Some(true),
            ..TelegramChatDto::default()
        }),
        ..TelegramMessageDto::default()
    };
    let saved = finalize_subscription(
        &state,
        &ports,
        &config,
        uid,
        &direct_msg,
        true,
        false,
        None,
    )
    .await?;
    assert!(!saved);
    assert!(state.borrow().persistent.subscriptions.is_empty());
    let calls = harness.telegram.recorded_calls();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::SendText { text, .. }
                if text.contains("Група спільноти бота призначена лише для обговорень та оновлень")
        )),
        "expected community forum refusal message, got: {calls:?}"
    );
    Ok(())
}

#[tokio::test]
async fn changing_groups_retires_old_day_previews_before_the_next_sync() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 5013;
    let mut sub = make_subscription("S5013", uid, "-10042", "kyiv", "", "Тестова", "1", "GPV1.1");
    let tz = config.time_zone();
    let today = Utc::now().with_timezone(&tz).date_naive();
    let tomorrow = today.succ_opt().ok_or("missing tomorrow")?;
    // A legacy post without a group tag and a newer post with an explicit group.
    for (date, group) in [(today, ""), (tomorrow, "GPV1.1")] {
        let epoch = dtek_core::time::local_day_epoch(date, tz);
        sub.day_messages.insert(
            epoch.to_string(),
            DayMessageState {
                day_epoch: epoch,
                message_id: 44,
                published_group_key: group.into(),
                schedule_slots_summary: "відключення: 10:00-12:00".into(),
                ..Default::default()
            },
        );
    }
    let pick = manage_group_pick_callback(&sub, "GPV4.1", 0);
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub);
    let details = "manage:details:S5013|0";
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, "details", details).await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing settings")?;
    let today = find_callback_matching(&rows, "manage:show_day:S5013|today|").ok_or("no today")?;
    let tomorrow =
        find_callback_matching(&rows, "manage:show_day:S5013|tomorrow|").ok_or("no tomorrow")?;

    dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, "pick", &pick).await?;
    let (_, text, rows) = latest_inline_rows(&harness).ok_or("missing updated settings")?;
    assert!(text.contains("4.1"), "{text}");
    assert!(find_callback_matching(&rows, "manage:show_day:").is_none());
    for old_button in [today, tomorrow] {
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, "old", &old_button).await?;
        let (_, text, _) = latest_inline_rows(&harness).ok_or("missing notice")?;
        assert!(text.contains("зараз недоступний"), "{text}");
        assert!(!text.contains("10:00-12:00"));
    }
    Ok(())
}

#[tokio::test]
async fn send_day_only_publishes_the_previewed_version_to_the_bound_topic_once() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 5012;
    let mut sub = make_subscription(
        "long-subscription-id-for-preview",
        uid,
        "-10042",
        "kyiv",
        "",
        "Тестова",
        "1",
        "GPV1.1",
    );
    sub.message_thread_id = Some(4);
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_address_line: false,
        ..Default::default()
    });
    let now = Utc::now();
    let epoch = now.timestamp();
    let key = epoch.to_string();
    let day = DayMessageState {
        day_epoch: epoch,
        message_id: 44,
        content_hash: "version-a".to_string(),
        schedule_slots_summary: "відключення: 10:00-12:00".to_string(),
        published_group_key: "GPV1.1".to_string(),
        ..Default::default()
    };
    sub.day_messages.insert(key.clone(), day.clone());
    let button = super::schedule_view::day_send_callback(&sub, &day, 0, config.time_zone(), now)
        .ok_or("missing preview action")?;
    assert!(button.len() <= 64);
    let mut private_sub = sub.clone();
    private_sub.channel_chat_id = uid.to_string();
    assert!(super::schedule_view::day_send_callback(
        &private_sub,
        &day,
        0,
        config.time_zone(),
        now
    )
    .is_none());
    assert!(super::schedule_view::day_send_callback(
        &sub,
        &day,
        0,
        config.time_zone(),
        now + Duration::days(2)
    )
    .is_none());

    for change in [
        "missing",
        "replaced",
        "chat",
        "topic",
        "group",
        "visibility",
        "revised",
        "paused",
        "line",
    ] {
        let mut edited = sub.clone();
        match change {
            "missing" => edited.day_messages.clear(),
            "replaced" => {
                edited.day_messages.clear();
                edited.day_messages.insert(
                    (epoch + 86400).to_string(),
                    DayMessageState {
                        day_epoch: epoch + 86400,
                        ..day.clone()
                    },
                );
            }
            "chat" => edited.channel_chat_id = "-10043".into(),
            "topic" => edited.message_thread_id = Some(8),
            "group" => edited.group_key = Some("GPV2.2".into()),
            "visibility" => edited.post_appearance_settings = None,
            "revised" => {
                edited
                    .day_messages
                    .get_mut(&key)
                    .ok_or("missing day")?
                    .content_hash = "version-b".into()
            }
            "paused" => edited.enabled = false,
            _ => edited.line_selection_needs_confirmation = true,
        }
        state
            .borrow_mut()
            .persistent
            .subscriptions
            .insert(sub.subscription_id.clone(), edited);
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, change, &button).await?;
    }
    assert!(!harness.telegram.recorded_calls().iter().any(|call|
        matches!(call, RecordedTelegramCall::SendText{chat_id,..} if chat_id.starts_with('-'))));
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub.clone());
    for cb in ["send", "double-click"] {
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 5, cb, &button).await?;
    }
    let posts = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .filter_map(|call| match call {
            RecordedTelegramCall::SendText {
                chat_id,
                text,
                thread_id,
                ..
            } if chat_id.starts_with('-') => Some((chat_id, text, thread_id)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(posts.len(), 1);
    let (chat, text, thread) = posts.first().ok_or("missing group post")?;
    assert_eq!(chat, "-10042");
    assert_eq!(*thread, Some(4));
    assert!(text.contains("10:00-12:00"));
    assert!(!text.contains("Тестова") && !text.contains('🏠'));
    Ok(())
}

#[test]
fn setup_visibility_is_applied_to_the_first_post_and_bad_aliases_are_rejected() -> TestResult {
    let mut sub = make_subscription("S500", 500, "-10", "kyiv", "", "Тестова", "1", "GPV1.1");
    let mut payload = json!({
        "type":"addressSelection", "regionId":"kyiv",
        "setupPreferences": { "destination":"chat", "notifyOnScheduleChanges":true,
            "notifyOnOutageInfoChanges":false, "reminderMinutes":0,
            "deleteOldMessageOnScheduleUpdate":false, "addressDisplay":"custom", "customAddressText":"   " }
    });
    assert!(super::webapp::try_parse_webapp_address_payload(&payload.to_string()).is_err());
    payload["setupPreferences"]["customAddressText"] = json!("Наш будинок");
    let full = sub.address_label.clone();
    for (mode, expected) in [
        ("custom", "Наш будинок"),
        ("hidden", ""),
        ("full", full.as_str()),
    ] {
        payload["setupPreferences"]["addressDisplay"] = json!(mode);
        let prefs = super::webapp::try_parse_webapp_address_payload(&payload.to_string())?
            .preferences
            .ok_or("missing preferences")?;
        super::webapp::apply_setup_preferences(&mut sub, &prefs);
        assert_eq!(crate::publication::public_address_label(&sub), expected);
        assert!(!sub.notify_on_outage_info_changes && !sub.dtek_outage_emergency_only);
    }
    // WebApp versions predating the emergency-only field can enable house notices.
    payload["setupPreferences"]["notifyOnOutageInfoChanges"] = json!(true);
    let prefs = super::webapp::try_parse_webapp_address_payload(&payload.to_string())?
        .preferences
        .ok_or("missing preferences")?;
    super::webapp::apply_setup_preferences(&mut sub, &prefs);
    assert!(sub.notify_on_outage_info_changes && sub.dtek_outage_emergency_only);
    Ok(())
}

#[tokio::test]
async fn schedule_navigation_preserves_the_recipient_page_and_main_menu() -> TestResult {
    use crate::parsing::try_resolve_input_command;
    let (state, harness, ports, config) = make_harness();
    let uid = 8151;
    for i in 1..=7 {
        let id = format!("S81{i}");
        let sub = make_subscription(
            &id,
            uid,
            "8151",
            "kyiv",
            "",
            "Хрещатик",
            &i.to_string(),
            "GPV1.1",
        );
        state.borrow_mut().persistent.subscriptions.insert(id, sub);
    }
    let mut channel = make_subscription(
        "S888",
        uid,
        "-100888",
        "kyiv",
        "",
        "Хрещатик",
        "7",
        "GPV1.1",
    );
    channel.channel_display_name = "Будинок".to_string();
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert("S888".into(), channel);
    let main = build_main_menu_buttons(&state.borrow(), &config, uid);
    assert_eq!(
        main,
        [
            "📅 Мої графіки",
            "➕ Додати графік",
            "🤖 GPT-помічник",
            "☰ Ще"
        ]
    );
    for (label, cmd) in [
        (&main[0][..], "/schedule"),
        (&main[1][..], "/add"),
        (&main[3][..], "/settings"),
        ("📋 Мої адреси", "/manage"),
        ("📣 Канали/групи", "/channels"),
        ("⚙️ Налаштування", "/settings"),
    ] {
        assert_eq!(
            try_resolve_input_command(label),
            Some((cmd.to_string(), String::new()))
        );
    }
    handle_private_command(&state, &ports, &config, uid, uid, "/schedule", "").await?;
    for (i, next) in [
        "manage:schedules:1",
        "manage:schedule:S888|1",
        "manage:open:S888|1",
        "manage:details:S888|1",
        "manage:open:S888|1",
        "manage:schedule:S888|1",
        "manage:schedules:1",
    ]
    .into_iter()
    .enumerate()
    {
        let (_, text, rows) = latest_inline_rows(&harness).ok_or("missing screen")?;
        if i == 1 {
            for recipient in ["мені", "Будинок"] {
                assert!(rows.iter().flatten().any(|b| matches!(b, InlineButton::Callback { text, .. }
                    if text.contains("Хрещатик") && text.contains('7') && text.contains(recipient))));
            }
        }
        if i == 2 || i == 5 {
            assert!(text.contains("Будинок"));
        }
        assert_eq!(
            find_callback_matching(&rows, next).as_deref(),
            Some(next),
            "step {i}"
        );
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 91, "nav", next).await?;
    }
    let (mid, text, rows) = latest_inline_rows(&harness).ok_or("missing page")?;
    assert_eq!(mid, 91);
    assert!(text.contains("Сторінка 2 з 2"));
    assert!(find_callback_matching(&rows, "manage:menu:0").is_some());
    assert!(harness.ops_store.sync_queue.lock().is_empty());
    assert!(state
        .borrow()
        .persistent
        .subscriptions
        .values()
        .all(|sub| sub.enabled));
    Ok(())
}

#[tokio::test]
async fn add_and_more_are_contextual_and_keep_unbound_addresses_reachable() -> TestResult {
    let (state, harness, ports, mut config) = make_harness();
    let uid = 8152;
    handle_private_command(&state, &ports, &config, uid, uid, "/add", "").await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("add")?;
    assert!(find_callback_matching(&rows, "manage:add:0").is_some());
    assert!(find_callback_matching(&rows, "manage:known_group:0").is_some());
    assert!(find_callback_matching(&rows, "shared:").is_none());
    config.data_api.enabled = true;
    config.data_api.automatic_bootstrap = false;
    for next in ["manage:settings:0", "manage:help:0", "manage:new:0"] {
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 71, "nav", next).await?;
        let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing navigation")?;
        let expected = match next {
            "manage:settings:0" => "manage:help:0",
            "manage:help:0" => "manage:new:0",
            _ => "manage:add:0",
        };
        assert!(find_callback_matching(&rows, expected).is_some());
        assert!(find_callback_matching(&rows, "manage:issues:").is_none());
        if next != "manage:help:0" {
            assert!(find_callback_matching(&rows, "shared:list:0").is_some());
        }
    }
    assert!(state.borrow().persistent.setup_sessions.is_empty());
    Ok(())
}

#[tokio::test]
async fn schedule_navigation_closes_the_wizard_only_after_delivery() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 8153;
    start_setup(&state, &ports, &config, uid, uid, None, None, 0).await?;
    assert!(state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key("8153"));
    harness
        .telegram
        .fail_chats_not_found
        .lock()
        .push(uid.to_string());
    handle_private_command(&state, &ports, &config, uid, uid, "/schedule", "").await?;
    assert!(state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key("8153"));
    harness.telegram.fail_chats_not_found.lock().clear();
    handle_private_command(&state, &ports, &config, uid, uid, "/schedule", "").await?;
    assert!(state.borrow().persistent.setup_sessions.is_empty());
    Ok(())
}

#[tokio::test]
async fn schedule_overview_and_issues_respect_the_owner_and_chat_scope() -> TestResult {
    use crate::parsing::{
        MAIN_MENU_ISSUES_BUTTON, MAIN_MENU_SCHEDULES_BUTTON, MAIN_MENU_SCHEDULE_BUTTON,
    };
    let (state, harness, ports, config) = make_harness();
    let uid = 7101;
    let mut sub = make_subscription("S7101", uid, "-10042", "kyiv", "", "Перший", "1", "GPV1.1");
    let epoch = Utc::now().timestamp();
    sub.day_messages.insert(
        epoch.to_string(),
        DayMessageState {
            day_epoch: epoch,
            message_id: 88,
            schedule_slots_summary: "відключення: 10:00-11:00".to_string(),
            ..Default::default()
        },
    );
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        quiet_hours_enabled: true,
        quiet_hours_start: 22,
        quiet_hours_end: 6,
        ..Default::default()
    });
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub.clone());
    assert!(build_main_menu_buttons(&state.borrow(), &config, uid)
        .contains(&MAIN_MENU_SCHEDULE_BUTTON.to_string()));
    handle_private_command(&state, &ports, &config, uid, uid, "/schedule", "").await?;
    let (_, text, _) = latest_inline_rows(&harness).ok_or("missing schedule")?;
    assert!(text.contains("10:00-11:00"));
    assert!(!text.contains("Джерело —"));
    assert!(text.contains("Час перевірки джерела недоступний."));
    let mut second = make_subscription("S7102", uid, "-10042", "kyiv", "", "Другий", "2", "GPV1.2");
    second.line_selection_needs_confirmation = true;
    second.message_thread_id = Some(7);
    second.post_appearance_settings = Some(PostAppearanceSettings {
        quiet_hours_enabled: true,
        quiet_hours_start: 5,
        quiet_hours_end: 8,
        ..Default::default()
    });
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(second.subscription_id.clone(), second);
    let other = make_subscription("S7103", 7103, "-11", "kyiv", "", "Сторонній", "3", "GPV2.2");
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(other.subscription_id.clone(), other);
    let buttons = build_main_menu_buttons(&state.borrow(), &config, uid);
    assert!(buttons.contains(&MAIN_MENU_SCHEDULES_BUTTON.to_string()));
    assert!(!buttons.contains(&MAIN_MENU_ISSUES_BUTTON.to_string()));
    handle_private_command(&state, &ports, &config, uid, uid, "/settings", "").await?;
    let (_, _, options) = latest_inline_rows(&harness).ok_or("missing options")?;
    assert!(find_callback_matching(&options, "manage:issues:0").is_some());
    assert_eq!(
        super::schedule_view::quiet_hours_label(&state.borrow(), "-10042").as_deref(),
        Some("22:00–08:00")
    );
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        91,
        "nav",
        "manage:open:S7101|0",
    )
    .await?;
    let (_, settings, _) = latest_inline_rows(&harness).ok_or("missing quiet hours")?;
    assert!(settings
        .lines()
        .any(|line| line == "🔕 Увесь чат без звуку 22:00–08:00."));
    handle_private_command(&state, &ports, &config, uid, uid, "/schedule", "").await?;
    let (_, _, choices) = latest_inline_rows(&harness).ok_or("missing choices")?;
    assert!(find_callback_matching(&choices, "manage:schedule:S7101").is_some());
    assert!(choices.iter().flatten().any(|button| matches!(
        button, InlineButton::Callback {text, data}
        if data.starts_with("manage:schedule:S7102") && text.starts_with("⚠️") && text.contains("Другий")
    )));
    assert!(find_callback_matching(&choices, "manage:schedule:S7103").is_none());
    handle_private_command(&state, &ports, &config, uid, uid, "/issues", "").await?;
    let (_, text, rows) = latest_inline_rows(&harness).ok_or("missing issues")?;
    assert!(text.contains("Підтвердьте лінію"));
    assert!(find_callback_matching(&rows, "manage:open:S7101").is_none());
    assert!(find_callback_matching(&rows, "manage:open:S7102").is_some());
    Ok(())
}

#[tokio::test]
async fn access_recovery_keeps_pause_until_the_owner_can_manage_the_target() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 7312;
    let mut sub = make_subscription("S7312", uid, "-100231", "kyiv", "", "Перший", "1", "GPV1.1");
    sub.enabled = false;
    sub.last_sync_error = Some(crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR.to_string());
    let button = manage_state_callback(&sub, "toggle", true, 0);
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub.clone());
    handle_private_command(&state, &ports, &config, uid, uid, "/issues", "").await?;
    let (_, text, _) = latest_inline_rows(&harness).ok_or("missing access notice")?;
    assert!(text.contains("право публікувати"));
    let bot_id = super::helpers::ensure_bot_user_id(&state, &ports, &config)
        .await
        .ok_or("missing bot id")?;
    for (status, can_post_messages, should_resume) in [
        ("administrator", None, false),
        ("administrator", Some(false), false),
        ("member", Some(true), false),
        ("administrator", Some(true), true),
    ] {
        harness.telegram.chat_members.lock().insert(
            (sub.channel_chat_id.clone(), bot_id),
            TelegramChatMemberInfo {
                success: true,
                status: Some("administrator".to_string()),
                can_post_messages,
                ..Default::default()
            },
        );
        harness.telegram.chat_members.lock().insert(
            (sub.channel_chat_id.clone(), uid),
            TelegramChatMemberInfo {
                success: true,
                status: Some(status.to_string()),
                ..Default::default()
            },
        );
        dispatch_manage_cb(&state, &ports, &config, uid, uid, 42, status, &button).await?;
        assert_eq!(
            state.borrow().persistent.subscriptions[&sub.subscription_id].enabled,
            should_resume
        );
        assert_eq!(
            harness.ops_store.sync_queue.lock().len(),
            usize::from(should_resume)
        );
    }
    Ok(())
}

#[tokio::test]
async fn known_group_picker_preserves_numbered_callbacks_and_filters_by_number() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 7401;
    let groups = (1..=60)
        .map(|n| (format!("GPV{n}.1"), json!({"1": "yes"})))
        .collect::<serde_json::Map<_, _>>();
    harness.collector.snapshots.lock().insert(
        "kyiv".into(),
        DtekRegionSnapshot {
            success: true,
            schedule_json: json!({"fact": {"data": {"1735689600": groups}}}).to_string(),
            ..Default::default()
        },
    );
    assert!(handle_private_command(&state, &ports, &config, uid, uid, "/group", "").await?);
    let (_, text, rows) = latest_inline_rows(&harness).ok_or("missing region picker")?;
    assert_eq!(text, "Оберіть регіон.");
    let region = find_callback_matching(&rows, "setup:region:kyiv|").ok_or("Kyiv button")?;
    let mid = state.borrow().persistent.setup_sessions[&uid.to_string()]
        .setup_wizard_message_id
        .ok_or("wizard message")?;
    handle_setup_callback(&state, &ports, &config, uid, uid, mid, "region", &region).await?;
    let (_, text, rows) = latest_inline_rows(&harness).ok_or("missing group picker")?;
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains("м. Київ") && text.contains("номер для пошуку"));
    assert_eq!(rows.len(), 17); // 15 rows of 4 groups plus back and cancel
    assert!(rows.iter().take(15).all(|row| row.len() == 4));
    for (i, button) in rows.iter().take(15).flatten().enumerate() {
        let n = i + 1;
        assert!(matches!(
            button,
            InlineButton::Callback { text, data }
                if text == &format!("{n}.1") && data.starts_with(&format!("setup:group:{n}|r"))
        ));
    }
    let old = find_callback_matching(&rows, "setup:group:1|").ok_or("original first group")?;
    let query = make_private_message(uid, uid, "8.1");
    assert!(handle_setup_message(&state, &ports, &config, uid, uid, &query).await?);
    let (_, _, filtered) = latest_inline_rows(&harness).ok_or("missing filtered picker")?;
    assert_eq!(filtered.len(), 3);
    assert_eq!(filtered[0].len(), 1);
    assert!(matches!(&filtered[0][0], InlineButton::Callback { text, .. } if text == "8.1"));
    let pick = find_callback_matching(&filtered, "setup:group:1|").ok_or("filtered group")?;
    assert_ne!(pick, old);
    handle_setup_callback(&state, &ports, &config, uid, uid, mid, "old", &old).await?;
    assert_eq!(
        state.borrow().persistent.setup_sessions[&uid.to_string()].step,
        SetupStep::AwaitGroupOnly
    );
    handle_setup_callback(&state, &ports, &config, uid, uid, mid, "group", &pick).await?;
    let (_, text, rows) = latest_inline_rows(&harness).ok_or("missing destination picker")?;
    let snapshot = state.borrow();
    let session = &snapshot.persistent.setup_sessions[&uid.to_string()];
    assert_eq!(session.setup_manual_group_key, "GPV8.1");
    assert_eq!(session.step, SetupStep::AwaitChannel);
    assert!(text.contains("м. Київ · Група 8.1"));
    assert!(text.contains(&format!("/link {}", session.channel_link_code)));
    assert!(text.contains("перешліть") && text.contains("адміністратором"));
    assert!(!text.contains("адрес") && !text.contains("GPV"));
    assert!(matches!(
        &rows[0][0],
        InlineButton::Callback { text, data }
            if text == "👤 Отримувати тут" && data.starts_with("setup:channel:private|r")
    ));
    Ok(())
}

#[tokio::test]
async fn address_group_picker_keeps_previous_mapping_until_keyboard_is_delivered() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 7402;
    harness.collector.snapshots.lock().insert(
        "kyiv".into(),
        DtekRegionSnapshot {
            success: true,
            schedule_json: make_sample_schedule_json(),
            ..Default::default()
        },
    );
    state.borrow_mut().persistent.setup_sessions.insert(
        uid.to_string(),
        SetupSessionState {
            user_id: uid,
            chat_id: uid,
            region_id: Some("kyiv".into()),
            step: SetupStep::AwaitAddressGroupSelection,
            setup_view_revision: 7,
            group_candidates: vec!["GPV1.1".into()],
            ..Default::default()
        },
    );
    let query = make_private_message(uid, uid, "3.2");
    harness.telegram.fail_chats_not_found.lock().push(uid.to_string());
    handle_setup_message(&state, &ports, &config, uid, uid, &query).await?;
    {
        let snapshot = state.borrow();
        let session = &snapshot.persistent.setup_sessions[&uid.to_string()];
        assert_eq!(session.setup_view_revision, 7);
        assert_eq!(session.group_candidates, ["GPV1.1"]);
    }
    harness.telegram.fail_chats_not_found.lock().clear();
    handle_setup_message(&state, &ports, &config, uid, uid, &query).await?;
    let (_, _, rows) = latest_inline_rows(&harness).ok_or("missing address group picker")?;
    assert!(matches!(
        &rows[0][0],
        InlineButton::Callback { text, data } if text == "3.2" && data == "setup:group_pick:1|r8"
    ));
    assert_eq!(
        state.borrow().persistent.setup_sessions[&uid.to_string()].group_candidates,
        ["GPV3.2"]
    );
    Ok(())
}

#[tokio::test]
async fn known_group_starts_a_private_chat_wizard_without_house_or_webapp() -> TestResult {
    let (state, _, ports, mut config) = make_harness();
    let uid = 7309;
    config.bot.setup_web_app_enabled = true;
    let button = crate::parsing::MAIN_MENU_GROUP_BUTTON;
    assert!(build_main_menu_buttons(&state.borrow(), &config, uid).contains(&button.to_string()));
    let (command, args) =
        crate::parsing::try_resolve_input_command(button).ok_or("group button")?;
    assert_eq!(command, "/group");
    assert!(handle_private_command(&state, &ports, &config, uid, uid, &command, &args).await?);
    let s = state.borrow();
    let session = s
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .ok_or("group session")?;
    assert!(session.group_only_setup && session.use_chat_fallback_mode);
    assert_eq!(session.step, SetupStep::AwaitRegion);
    assert!(session.house.is_none());
    Ok(())
}

#[tokio::test]
async fn emergency_sound_is_independent_of_emergency_only_and_survives_older_settings() -> TestResult
{
    let (state, _, ports, config) = make_harness();
    let uid = 7308;
    let mut sub = make_subscription(
        "S7308",
        uid,
        "-1007341",
        "kyiv",
        "",
        "Вулиця",
        "1",
        "GPV1.1",
    );
    sub.notify_on_outage_info_changes = true;
    sub.dtek_outage_emergency_only = true;
    let callback = manage_state_callback(&sub, "emergency_sound", false, 0);
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub.clone());
    dispatch_manage_cb(&state, &ports, &config, uid, uid, 55, "silent", &callback).await?;
    let s = state.borrow();
    let live = &s.persistent.subscriptions[&sub.subscription_id];
    assert!(live.dtek_outage_emergency_only && live.notify_on_outage_info_changes);
    assert!(live
        .post_appearance_settings
        .as_ref()
        .is_some_and(|pa| !pa.emergency_sound_enabled));
    let mut update = super::post_appearance::PostAppearanceWebAppUpdate::from_json_value(
        &json!({"showDateLine":false}),
    )
    .ok_or("legacy settings")?;
    update.inherit_omitted_image_template_fields(live.post_appearance_settings.as_ref());
    assert!(!update.settings.emergency_sound_enabled);
    Ok(())
}

#[tokio::test]
async fn move_a_paused_chat_preserves_subscription_but_does_not_copy_messages_or_public_address(
) -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 7314;
    let mut sub = make_subscription(
        "S7314",
        uid,
        "-100224",
        "kyiv",
        "",
        "Тестова",
        "1",
        "GPV1.1",
    );
    sub.enabled = false;
    sub.manual_group_key = Some("GPV1.1".into());
    sub.last_sync_error = Some(crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR.to_string());
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        quiet_hours_enabled: true,
        quiet_hours_ranges: vec![
            QuietHoursRange { start: 22, end: 7 },
            QuietHoursRange { start: 13, end: 15 },
        ],
        ..Default::default()
    });
    sub.day_messages.insert(
        "old".into(),
        DayMessageState {
            message_id: 33,
            ..Default::default()
        },
    );
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub.clone());
    dispatch_manage_cb(
        &state,
        &ports,
        &config,
        uid,
        uid,
        55,
        "moving",
        "manage:move:S7314|0",
    )
    .await?;
    let code = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&uid.to_string())
        .ok_or("moving session")?
        .channel_link_code
        .clone();
    assert!(!code.is_empty());
    let link = TelegramMessageDto {
        message_id: 73,
        chat: Some(TelegramChatDto {
            id: -100225,
            chat_type: Some("channel".into()),
            ..Default::default()
        }),
        text: Some(format!("/link {code}")),
        ..Default::default()
    };
    assert!(handle_channel_link_code(&state, &ports, &config, &link).await?);
    let s = state.borrow();
    assert_eq!(s.persistent.subscriptions.len(), 1);
    let live = &s.persistent.subscriptions[&sub.subscription_id];
    assert_eq!(live.channel_chat_id, "-100225");
    assert!(live.enabled && live.day_messages.is_empty() && live.last_sync_error.is_none());
    let pa = live.post_appearance_settings.as_ref().ok_or("appearance")?;
    assert!(pa.quiet_hours_enabled);
    assert_eq!(pa.quiet_ranges().collect::<Vec<_>>(), [(22, 7), (13, 15)]);
    assert!(crate::publication::public_address_label(live).is_empty());
    assert_eq!(harness.ops_store.sync_queue.lock().len(), 1);
    Ok(())
}

#[tokio::test]
async fn group_setup_matches_region_across_chat_and_mini_app() -> TestResult {
    for (stored_city, new_city) in [("", "Бровари"), ("Бровари", "")] {
        let (state, harness, ports, config) = make_harness();
        let uid = 7342;
        let mut old = make_subscription(
            "S7342",
            uid,
            "7342",
            "kyiv_obl",
            stored_city,
            "",
            "",
            "GPV3.1",
        );
        old.manual_group_key = old.group_key.clone();
        old.enabled = false;
        old.notify_on_schedule_changes = false;
        let mut other_thread = old.clone();
        other_thread.message_thread_id = Some(17);
        other_thread.subscription_id = "S010".into();
        {
            let mut s = state.borrow_mut();
            for sub in [old, other_thread] {
                s.persistent
                    .subscriptions
                    .insert(sub.subscription_id.clone(), sub);
            }
            s.upsert_setup_session(SetupSessionState {
                user_id: uid,
                chat_id: uid,
                step: SetupStep::AwaitChannel,
                region_id: Some("kyiv_obl".into()),
                city: Some(new_city.into()),
                street: Some(String::new()),
                house: Some(String::new()),
                setup_manual_group_key: "GPV3.1".into(),
                group_only_setup: new_city.is_empty(),
                ..Default::default()
            });
        }
        let msg = TelegramMessageDto {
            sender_chat: Some(TelegramChatDto {
                id: uid,
                chat_type: Some("private".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            super::setup_wizard::finalize_subscription(
                &state, &ports, &config, uid, &msg, false, true, None
            )
            .await?
        );
        let s = state.borrow();
        assert_eq!(s.persistent.subscriptions.len(), 2);
        let current = &s.persistent.subscriptions["S7342"];
        assert!(!current.enabled && !current.notify_on_schedule_changes);
        assert_eq!(
            s.persistent.subscriptions["S010"].message_thread_id,
            Some(17)
        );
        assert!(harness.ops_store.sync_queue.lock().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn private_webapp_retry_keeps_private_destination() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 7400;
    state.borrow_mut().upsert_setup_session(SetupSessionState {
        user_id: uid,
        chat_id: uid,
        region_id: Some("kyiv".into()),
        setup_manual_group_key: "GPV3.1".into(),
        web_app_preferences: Some(dtek_core::models::SetupWebAppPreferences {
            destination: "private".into(),
            ..Default::default()
        }),
        ..Default::default()
    });
    harness
        .telegram
        .chats
        .lock()
        .insert(uid.to_string(), TelegramChatInfo::default());
    super::setup_wizard::move_to_await_channel_step(&state, &ports, &config, uid).await?;
    let (_, prompt, rows) = latest_inline_rows(&harness).ok_or("missing retry")?;
    assert_eq!(*harness.telegram.get_chat_calls.lock(), [uid.to_string()]);
    assert!(!prompt.contains("/link") && prompt.contains("Повторіть"));
    assert!(find_callback_matching(&rows, "setup:channel:private").is_some());
    assert!(state.borrow().persistent.setup_sessions[&uid.to_string()]
        .channel_link_code
        .is_empty());
    let forwarded = TelegramMessageDto {
        forward_from_chat: Some(TelegramChatDto {
            id: -1001234,
            chat_type: Some("channel".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(
        !super::setup_wizard::finalize_subscription(
            &state, &ports, &config, uid, &forwarded, false, false, None
        )
        .await?
    );
    assert!(state.borrow().persistent.subscriptions.is_empty());
    harness.telegram.chats.lock().clear();
    assert!(super::setup_wizard::try_complete_private_setup(&state, &ports, &config, uid).await?);
    assert_eq!(
        state
            .borrow()
            .persistent
            .subscriptions
            .values()
            .next()
            .ok_or("no sub")?
            .channel_chat_id,
        uid.to_string()
    );
    Ok(())
}

#[tokio::test]
async fn mini_app_chat_destination_does_not_ask_for_a_second_choice() -> TestResult {
    let (state, harness, ports, config) = make_harness();
    let uid = 7427;
    state.borrow_mut().upsert_setup_session(SetupSessionState {
        user_id: uid,
        chat_id: uid,
        region_id: Some("kyiv".into()),
        setup_manual_group_key: "GPV3.1".into(),
        web_app_preferences: Some(dtek_core::models::SetupWebAppPreferences {
            destination: "chat".into(),
            ..Default::default()
        }),
        ..Default::default()
    });
    super::setup_wizard::move_to_await_channel_step(&state, &ports, &config, uid).await?;
    let (_, prompt, rows) = latest_inline_rows(&harness).ok_or("missing destination")?;
    assert!(prompt.contains("/link") && !prompt.contains("Куди надсилати"));
    assert!(find_callback_matching(&rows, "setup:channel:private").is_none());
    assert!(find_callback_matching(&rows, "setup:back").is_some());
    assert!(find_callback_matching(&rows, "setup:cancel").is_some());
    Ok(())
}
