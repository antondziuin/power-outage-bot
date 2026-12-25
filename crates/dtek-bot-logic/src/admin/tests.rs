use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::Ordering;

use chrono::{DateTime, Duration, TimeZone, Utc};

use dtek_core::models::{
    ChannelSubscriptionState, DayMessageState, DtekAddressLookupResult, DtekRegionSnapshot,
    PostAppearanceSettings, ResolvedAddressScheduleEntry, ScheduleDeliveryMetric,
    SetupSessionState, TelegramChatInfo, UserPreferencesState,
};
use dtek_core::time::local_day_epoch;

use crate::admin::{
    admin_design_id, build_admin_audience_totals, build_admin_design_sample_json,
    capture_admin_photo_targets, cleanup_admin_chat_insights_cache, delivery_reason_label,
    delivery_status_label, design_preset_label, format_delivery_duration, get_admin_user_summaries,
    handle_admin_callback, handle_admin_command, handle_schedule_audit_command,
    handle_schedule_backfill_cancel_command, handle_schedule_replay_command,
    is_admin_photo_current, join_admin_background_jobs, parse_replay_json_payload,
    parse_replay_run_payload, parse_schedule_audit_args, parse_schedule_backfill_cancel_args,
    parse_schedule_replay_args, regenerate_admin_photos_snapshot, resolve_replay_address_stream_id,
    try_handle_pending_broadcast_input, AdminCallbackOutcome, AdminCallbackRequest, AdminContext,
    AdminRuntime, ReplayWindow, ADMIN_CHAT_INSIGHTS_MAX_ENTRIES,
};
use crate::parsing::short_callback_hash;
use crate::ports::{BotRuntimeConfig, InlineButton, SendLane};
use crate::state::{AdminChatInsights, BotRuntimeState, PendingAdminBroadcastState, StateHandle};
use crate::test_doubles::{MockBotHarness, RecordedTelegramCall};

const ADMIN_ID: i64 = 1001;
const USER_ID: i64 = 2002;

fn test_config() -> BotRuntimeConfig {
    let mut config = BotRuntimeConfig::default();
    config.bot.bot_token = "123456:TEST_TOKEN".to_string();
    config.bot.admin_user_ids = vec![ADMIN_ID];
    config.bot.region_sources.insert(
        "kyiv".to_string(),
        "https://dtek-kem.com.ua/ua/shutdowns".to_string(),
    );
    config
        .bot
        .region_affiliations
        .insert("kyiv".to_string(), "м. Київ".to_string());
    config
}

fn new_runtime() -> (
    Rc<RefCell<BotRuntimeState>>,
    StateHandle,
    Rc<RefCell<AdminRuntime>>,
) {
    let (rt, handle) = BotRuntimeState::new();
    (
        Rc::new(RefCell::new(rt)),
        handle,
        Rc::new(RefCell::new(AdminRuntime::new())),
    )
}

fn make_subscription(
    id: &str,
    owner: i64,
    chat_id: &str,
    address: &str,
    enabled: bool,
) -> ChannelSubscriptionState {
    ChannelSubscriptionState {
        subscription_id: id.to_string(),
        owner_user_id: owner,
        channel_chat_id: chat_id.to_string(),
        channel_display_name: format!("Chat {chat_id}"),
        region_id: "kyiv".to_string(),
        city: String::new(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        address_label: address.to_string(),
        group_key: Some("GPV1.1".to_string()),
        group_label: Some("Група 1.1".to_string()),
        enabled,
        ..ChannelSubscriptionState::default()
    }
}

fn build_compact_audit_schedule_json(day_epoch: i64, state_token: &str) -> String {
    let mut day_slots = serde_json::Map::new();
    for hour in 1..=24 {
        day_slots.insert(
            hour.to_string(),
            serde_json::Value::String(state_token.to_string()),
        );
    }
    let mut day_schedules = serde_json::Map::new();
    day_schedules.insert(day_epoch.to_string(), serde_json::Value::Object(day_slots));
    serde_json::json!({
        "groupKey": "GPV1.1",
        "groupLabel": "Група 1.1",
        "todayEpoch": day_epoch,
        "daySchedules": day_schedules
    })
    .to_string()
}

#[tokio::test]
async fn non_admin_is_rejected_on_all_commands_and_callbacks() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();
    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    let res = handle_admin_command(ctx, USER_ID, USER_ID).await;
    assert!(res.is_ok());

    let callbacks = [
        "admin:users:0",
        "admin:open:2002|0",
        "admin:utoggle:S1|2002|0|0",
        "admin:metrics:sources",
        "admin:md:upd1|0",
        "admin:designs:0",
        "admin:design:abc|0",
        "admin:rephoto:0",
        "admin:bcast:compose",
        "admin:bsend:0",
        "admin:bcancel:0",
        "admin:rsubs:0",
    ];
    for cb in callbacks {
        let outcome = handle_admin_callback(
            ctx,
            &handle,
            AdminCallbackRequest {
                chat_id: USER_ID,
                user_id: USER_ID,
                callback_message_id: 10,
                callback_id: "cb-unauth",
                callback_data: Some(cb),
            },
        )
        .await;
        assert!(matches!(outcome, Ok(AdminCallbackOutcome::Unauthorized)));
    }

    assert!(
        handle_schedule_audit_command(&ports, &config, USER_ID, USER_ID, "10")
            .await
            .is_ok()
    );
    assert!(handle_schedule_replay_command(ctx, USER_ID, USER_ID, "10")
        .await
        .is_ok());
    assert!(handle_schedule_backfill_cancel_command(
        &state,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        "days=1 dry=1"
    )
    .await
    .is_ok());

    let calls = harness.telegram.recorded_calls();
    let denied_texts = calls
        .iter()
        .filter(|c| matches!(c, RecordedTelegramCall::SendText { text, .. } if text.contains("Немає доступу")))
        .count();
    assert_eq!(denied_texts, 4);

    let unauth_toasts = calls
        .iter()
        .filter(|c| {
            matches!(
                c,
                RecordedTelegramCall::AnswerCallback {
                    text: Some(t),
                    ..
                } if t == "Немає доступу."
            )
        })
        .count();
    assert_eq!(unauth_toasts, callbacks.len());

    // Revoked admin with stale pending broadcast state is cleared and rejected.
    state.borrow_mut().pending_admin_broadcasts.insert(
        USER_ID,
        PendingAdminBroadcastState {
            awaiting_text: true,
            message_text: String::new(),
            created_at_utc: Utc::now(),
        },
    );
    let handled =
        try_handle_pending_broadcast_input(&state, &admin, &ports, &config, USER_ID, USER_ID, "hi")
            .await;
    assert!(matches!(handled, Ok(false)));
    assert!(!state
        .borrow()
        .pending_admin_broadcasts
        .contains_key(&USER_ID));
}

#[tokio::test]
async fn admin_users_pagination_insights_cache_and_toggle_flow() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();

    {
        let mut st = state.borrow_mut();
        for idx in 1..=10i64 {
            let sub = make_subscription(
                &format!("S{idx:08}"),
                3000 + idx,
                &if idx == 1 {
                    "-100999".to_string()
                } else {
                    (3000 + idx).to_string()
                },
                &format!("Київ, вул. Тестова, {idx}"),
                true,
            );
            st.persistent
                .subscriptions
                .insert(sub.subscription_id.clone(), sub);
        }
        // User 3001 gets a second subscription with a sync error so they sort first.
        let mut extra =
            make_subscription("S99999999", 3001, "3001", "Київ, вул. Додаткова, 2", true);
        extra.last_sync_error = Some("Timeout".to_string());
        st.persistent
            .subscriptions
            .insert(extra.subscription_id.clone(), extra);
        st.persistent.setup_sessions.insert(
            "4444".to_string(),
            SetupSessionState {
                user_id: 4444,
                chat_id: 4444,
                ..SetupSessionState::default()
            },
        );
    }

    harness.telegram.chats.lock().insert(
        "-100999".to_string(),
        TelegramChatInfo {
            success: true,
            chat_id: Some("-100999".to_string()),
            chat_type: Some("channel".to_string()),
            title: Some("Test Channel".to_string()),
            username: Some("dtek_test_chan".to_string()),
            is_forum: None,
            error_text: None,
            status_code: Some(200),
        },
    );

    let summaries = get_admin_user_summaries(&state.borrow().persistent);
    assert_eq!(summaries.len(), 11);
    assert_eq!(summaries[0].user_id, 3001);
    assert_eq!(summaries[0].address_count, 2);
    assert_eq!(summaries[0].error_address_count, 1);

    let totals = build_admin_audience_totals(&state, &admin, &ports, &config).await;
    assert_eq!(totals.channel_chats, 1);
    assert_eq!(totals.channel_audience, 10);
    assert_eq!(totals.private_chats, 10);
    assert_eq!(totals.total_audience, 20);

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    // /admin renders page 0 (8 users + next page arrow)
    assert!(handle_admin_command(ctx, ADMIN_ID, ADMIN_ID).await.is_ok());

    let calls = harness.telegram.recorded_calls();
    let main_card = calls.iter().find_map(|c| match c {
        RecordedTelegramCall::SendInlineKeyboard { text, rows, .. } => Some((text, rows)),
        _ => None,
    });
    assert!(main_card.is_some());
    if let Some((text, rows)) = main_card {
        assert!(text.contains("Сторінка: 1/2"));
        assert!(text.contains("Користувачів: 11"));
        assert!(text.contains("Сума аудиторії: 20"));
        assert!(text.contains("Активних підписок із непідтвердженою групою"));
        assert!(text.contains("повторні спроби недоступні"));
        assert!(text.contains("Прострочених нагадувань від запуску"));
        let has_next = rows
            .iter()
            .flatten()
            .any(|b| matches!(b, InlineButton::Callback { data, .. } if data == "admin:users:1"));
        assert!(has_next);
    }

    // Open user 3001 addresses and verify channel link https://t.me/dtek_test_chan
    let open_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 100,
            callback_id: "cb-open",
            callback_data: Some("admin:open:3001|0"),
        },
    )
    .await;
    assert!(matches!(open_res, Ok(AdminCallbackOutcome::Handled)));

    let has_channel_link = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::EditInlineKeyboard { text, .. }
                if text.contains("https://t.me/dtek_test_chan")
        )
    });
    assert!(has_channel_link);

    // Toggle subscription S00000001 -> disabled + owner notified
    let toggle_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 100,
            callback_id: "cb-toggle",
            callback_data: Some("admin:utoggle:S00000001|3001|0|0"),
        },
    )
    .await;
    assert!(matches!(toggle_res, Ok(AdminCallbackOutcome::Handled)));
    assert!(!state.borrow().persistent.subscriptions["S00000001"].enabled);

    let owner_notified = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == "3001" && text.contains("Підписку вимкнено") && text.contains("@example_power_bot")
        )
    });
    assert!(owner_notified);

    // Test insights cache max-size trim (2000 entries)
    {
        let mut st = state.borrow_mut();
        let mut adm = admin.borrow_mut();
        let base = Utc::now();
        for i in 0..(ADMIN_CHAT_INSIGHTS_MAX_ENTRIES + 25) {
            st.admin_chat_insights.insert(
                format!("chat-{i}"),
                AdminChatInsights {
                    fetched_at_utc: base + Duration::seconds(i as i64),
                    member_count: Some(1),
                    username: None,
                    title: None,
                    failed: false,
                },
            );
        }
        cleanup_admin_chat_insights_cache(&mut st, &mut adm, base + Duration::minutes(10));
        assert_eq!(
            st.admin_chat_insights.len(),
            ADMIN_CHAT_INSIGHTS_MAX_ENTRIES
        );
    }
}

#[tokio::test]
async fn admin_broadcast_composer_preview_confirm_and_background_delivery() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();

    {
        let mut st = state.borrow_mut();
        // Owner 5001: active & deliverable
        let s1 = make_subscription("S1", 5001, "5001", "Київ, 1", true);
        // Owner 5002: active, will return 403 blocked during send
        let s2 = make_subscription("S2", 5002, "5002", "Київ, 2", true);
        // Owner 5003: already marked blocked in preferences (excluded from recipient list)
        let s3 = make_subscription("S3", 5003, "5003", "Київ, 3", true);
        // Owner 5004: disabled subscription (excluded)
        let s4 = make_subscription("S4", 5004, "5004", "Київ, 4", false);
        st.persistent.subscriptions.insert("S1".into(), s1);
        st.persistent.subscriptions.insert("S2".into(), s2);
        st.persistent.subscriptions.insert("S3".into(), s3);
        st.persistent.subscriptions.insert("S4".into(), s4);
        st.persistent.user_preferences.insert(
            "5003".to_string(),
            UserPreferencesState {
                telegram_blocked_at_utc: Some(Utc::now()),
                ..UserPreferencesState::default()
            },
        );
    }
    harness
        .telegram
        .fail_chats_403
        .lock()
        .push("5002".to_string());

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    // Step 1: open composer via admin:bcast:compose
    let bcast_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 200,
            callback_id: "cb-bcast",
            callback_data: Some("admin:bcast:compose"),
        },
    )
    .await;
    assert!(matches!(bcast_res, Ok(AdminCallbackOutcome::Handled)));
    assert!(state
        .borrow()
        .pending_admin_broadcasts
        .contains_key(&ADMIN_ID));

    let composer_has_count = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::EditInlineKeyboard { text, .. }
                if text.contains("Отримувачів (активна адреса): 2")
        )
    });
    assert!(composer_has_count);

    // Step 2: submit long message (> 1200 chars) -> preview truncated to <= 1200 chars
    let long_draft = "А".repeat(1400);
    let captured = try_handle_pending_broadcast_input(
        &state,
        &admin,
        &ports,
        &config,
        ADMIN_ID,
        ADMIN_ID,
        &long_draft,
    )
    .await;
    assert!(matches!(captured, Ok(true)));
    assert_eq!(
        state.borrow().pending_admin_broadcasts[&ADMIN_ID].message_text,
        long_draft
    );

    let confirm_ok = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::EditInlineKeyboard { text, rows, .. }
                if text.contains("Адмінка: підтвердження розсилки")
                    && text.contains("...")
                    && rows.iter().flatten().any(|b| matches!(b, InlineButton::Callback { data, .. } if data == "admin:bsend:0"))
        )
    });
    assert!(confirm_ok);

    // Step 3: confirm broadcast -> background task delivers on SendLane::Background
    let send_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 200,
            callback_id: "cb-bsend",
            callback_data: Some("admin:bsend:0"),
        },
    )
    .await;
    assert!(matches!(send_res, Ok(AdminCallbackOutcome::Handled)));
    assert!(!state
        .borrow()
        .pending_admin_broadcasts
        .contains_key(&ADMIN_ID));

    join_admin_background_jobs(&admin).await;

    // Drain background ApplyBlockedTransition for 5002
    state.borrow_mut().drain_commands();
    assert!(state.borrow().blocked_recipient_since(5002).is_some());

    let calls = harness.telegram.recorded_calls();
    let delivered_bg = calls.iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendText {
                chat_id,
                lane: SendLane::Background,
                ..
            } if chat_id == "5001"
        )
    });
    assert!(delivered_bg);

    let summary_sent = calls.iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == &ADMIN_ID.to_string()
                    && text.contains("доставлено 1/2")
                    && text.contains("заблоковано: 1")
        )
    });
    assert!(summary_sent);
}

#[tokio::test]
async fn admin_delivery_metrics_and_diagnostics_rendering() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();

    let detected = Utc
        .with_ymd_and_hms(2026, 6, 1, 10, 0, 0)
        .single()
        .unwrap_or_else(Utc::now);
    let mut stages = BTreeMap::new();
    stages.insert("render".to_string(), 1400.0);
    stages.insert("send".to_string(), 650.0);

    harness
        .ops_store
        .delivery_metrics
        .lock()
        .push(ScheduleDeliveryMetric {
            source_key: "dtek-kyiv".to_string(),
            source_name: "м. Київ".to_string(),
            update_id: "upd-42".to_string(),
            detected_at_utc: detected,
            source_updated_at_utc: Some(detected),
            data_api_snapshot_id: Some(77),
            data_api_observed_at_utc: Some(detected - Duration::seconds(2)),
            finished_at_utc: Some(detected + Duration::seconds(5)),
            status: "completed".to_string(),
            expected: 10,
            delivered: 9,
            unchanged: 1,
            failed: 0,
            superseded: 0,
            excluded: 0,
            first_delivery_milliseconds: Some(800.0),
            worst_delivery_milliseconds: Some(4200.0),
            worst_queue_wait_milliseconds: Some(300.0),
            stage_milliseconds: stages,
        });

    assert_eq!(format_delivery_duration(None), "—");
    assert_eq!(format_delivery_duration(Some(450.0)), "450 мс");
    assert_eq!(format_delivery_duration(Some(4200.0)), "4.2 с");
    assert_eq!(format_delivery_duration(Some(125_000.0)), "2 хв 5 с");
    assert_eq!(delivery_status_label("completed"), "завершено");
    assert_eq!(
        delivery_reason_label("rate-limited"),
        "Telegram обмежив частоту"
    );

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    let sources_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 300,
            callback_id: "cb-metrics",
            callback_data: Some("admin:metrics:sources"),
        },
    )
    .await;
    assert!(matches!(sources_res, Ok(AdminCallbackOutcome::Handled)));
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(
            call,
            RecordedTelegramCall::EditInlineKeyboard { text, .. }
                if text.contains("Активних підписок із непідтвердженою групою")
                    && text.contains("повторні спроби недоступні")
                    && text.contains("Прострочених нагадувань від запуску")
        )));

    let source_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 300,
            callback_id: "cb-metrics-kyiv",
            callback_data: Some("admin:metrics:dtek-kyiv|0"),
        },
    )
    .await;
    assert!(matches!(source_res, Ok(AdminCallbackOutcome::Handled)));

    let diag_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 300,
            callback_id: "cb-md",
            callback_data: Some("admin:md:upd-42|0|all"),
        },
    )
    .await;
    assert!(matches!(diag_res, Ok(AdminCallbackOutcome::Handled)));

    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::EditInlineKeyboard { text, .. }
            if text.contains("Знімок Data API №77") && text.contains("4.2 с")
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::EditInlineKeyboard { text, .. }
            if text.contains("🔎 Підписки оновлення графіка")
    )));
}

#[tokio::test]
async fn admin_designs_gallery_sample_render_and_html_export() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();

    let mut sub_custom =
        make_subscription("SCUSTOM1", 7001, "7001", "Київ, вул. <Дизайн>, 1", true);
    sub_custom.post_appearance_settings = Some(PostAppearanceSettings {
        image_template_id: "custom".to_string(),
        custom_image_template_html: Some("<html><body>{{schedule}}</body></html>".to_string()),
        ..PostAppearanceSettings::default()
    });
    state
        .borrow_mut()
        .persistent
        .subscriptions
        .insert("SCUSTOM1".to_string(), sub_custom.clone());

    assert_eq!(admin_design_id(&sub_custom), "custom");
    assert_eq!(design_preset_label(Some("bolt")), "Стиль ДТЕК");

    let sample_json = build_admin_design_sample_json(&["GPV1.1".to_string()], 1_750_000_000);
    assert!(sample_json.contains("GPV1.1"));
    assert!(sample_json.contains("time_zone"));

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    let selector = short_callback_hash("SCUSTOM1");
    let list_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 400,
            callback_id: "cb-designs",
            callback_data: Some("admin:designs:0"),
        },
    )
    .await;
    assert!(matches!(list_res, Ok(AdminCallbackOutcome::Handled)));

    // Render sample PNG via background job
    let img_data = format!("admin:dimg:{selector}|0");
    let img_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 400,
            callback_id: "cb-dimg",
            callback_data: Some(&img_data),
        },
    )
    .await;
    assert!(matches!(img_res, Ok(AdminCallbackOutcome::Handled)));
    join_admin_background_jobs(&admin).await;
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 1);

    // Export HTML via send_document
    let html_data = format!("admin:dhtml:{selector}|0");
    let html_res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 400,
            callback_id: "cb-dhtml",
            callback_data: Some(&html_data),
        },
    )
    .await;
    assert!(matches!(html_res, Ok(AdminCallbackOutcome::Handled)));

    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendPhoto {
            file_name,
            caption,
            lane: SendLane::Background,
            ..
        } if file_name == "design-sample.png" && caption.contains("&lt;Дизайн&gt;")
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendDocument { file_name, bytes_len, .. }
            if file_name.ends_with(".html") && *bytes_len > 0
    )));
}

#[tokio::test]
async fn admin_photo_refresh_checks_freshness_and_updates_on_background_lane() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();

    let tz = config.time_zone();
    let today_epoch = local_day_epoch(Utc::now().with_timezone(&tz).date_naive(), tz);
    let sample_json = build_admin_design_sample_json(&["GPV1.1".to_string()], today_epoch);

    let mut sub = make_subscription("SPHOTO1", 8001, "8001", "Київ, Хрещатик 1", true);
    sub.day_messages.insert(
        today_epoch.to_string(),
        DayMessageState {
            day_epoch: today_epoch,
            message_id: 777,
            content_hash: "hash-1".to_string(),
            ..DayMessageState::default()
        },
    );
    {
        let mut st = state.borrow_mut();
        st.persistent
            .subscriptions
            .insert("SPHOTO1".to_string(), sub);
        st.publish_snapshot();
    }

    let mut addr_results = HashMap::new();
    addr_results.insert(
        "SPHOTO1".to_string(),
        DtekAddressLookupResult {
            success: true,
            group_key: Some("GPV1.1".to_string()),
            ..DtekAddressLookupResult::default()
        },
    );
    harness.collector.snapshots.lock().insert(
        "kyiv".to_string(),
        DtekRegionSnapshot::ok(sample_json, addr_results, None, None),
    );

    let targets =
        capture_admin_photo_targets(&state.borrow(), &handle, &config, ports.renderer.as_ref());
    assert_eq!(targets.len(), 1);
    assert!(is_admin_photo_current(
        &handle.snapshot(),
        &handle,
        &targets[0],
        Some(&targets[0].days[0]),
        ports.renderer.as_ref()
    ));

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };
    let res = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 500,
            callback_id: "cb-rephoto",
            callback_data: Some("admin:rephoto:0"),
        },
    )
    .await;
    assert!(matches!(res, Ok(AdminCallbackOutcome::Handled)));
    join_admin_background_jobs(&admin).await;

    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::EditPhotoMedia { chat_id, message_id: 777, .. } if chat_id == "8001"
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, .. }
            if chat_id == &ADMIN_ID.to_string() && text.contains("Оновлено: 1")
    )));

    // Stale target detection after revision bump:
    handle.bump_data_api_user_revision(8001);
    assert!(!is_admin_photo_current(
        &handle.snapshot(),
        &handle,
        &targets[0],
        Some(&targets[0].days[0]),
        ports.renderer.as_ref()
    ));

    // Revoked admin stops immediately:
    let mut revoked_cfg = config.clone();
    revoked_cfg.bot.admin_user_ids.clear();
    let stopped =
        regenerate_admin_photos_snapshot(&ports, &revoked_cfg, &handle, ADMIN_ID, &targets).await;
    assert!(matches!(stopped, Ok(s) if s.stopped_by_auth));
}

#[tokio::test]
async fn schedule_audit_jsonl_export_replay_args_and_backfill_cancel() {
    // Pure parser checks
    let audit = parse_schedule_audit_args("999 sub=S123");
    assert!(
        matches!(audit, Ok(a) if a.limit == 500 && a.subscription_key.as_deref() == Some("S123"))
    );
    assert!(parse_schedule_audit_args("sub=").is_err());

    let replay =
        parse_schedule_replay_args("80 sub=S123 addr=ABCDEF0123456789 chat=-1001 thread=9");
    assert!(matches!(
        replay,
        Ok(r) if r.limit == 80
            && r.subscription_key.as_deref() == Some("S123")
            && r.address_stream_id.as_deref() == Some("ABCDEF0123456789")
            && r.target_chat_id.as_deref() == Some("-1001")
            && r.target_thread_id == Some(9)
    ));
    assert!(parse_schedule_replay_args("thread=0").is_err());
    assert!(parse_schedule_replay_args("addr=xyz").is_err());

    let backfill = parse_schedule_backfill_cancel_args("hours=12 sub=S1 dry=1");
    assert!(matches!(backfill, Ok(b) if b.dry_run && b.lookback_label == "12 год."));
    assert!(parse_schedule_backfill_cancel_args("days=2 hours=3").is_err());

    let run_p = parse_replay_run_payload("S1|ABCDEF0123456789|2d|3");
    assert!(matches!(
        run_p,
        Some(p) if p.subscription_key == "S1" && p.window == ReplayWindow::LastTwoDays && p.return_page == 3
    ));
    let json_p = parse_replay_json_payload("S1|ABCDEF0123456789|1");
    assert!(matches!(json_p, Some(p) if p.subscription_key == "S1" && p.return_page == 1));

    // Integration with MockBotHarness
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, admin) = new_runtime();

    let tz = config.time_zone();
    let tomorrow = Utc::now().with_timezone(&tz).date_naive() + Duration::days(1);
    let tomorrow_epoch = local_day_epoch(tomorrow, tz);

    let e1 = ResolvedAddressScheduleEntry {
        entry_id: 1,
        captured_at_utc: Utc::now() - Duration::hours(2),
        region_id: "kyiv".to_string(),
        subscription_key: "S1".to_string(),
        city: String::new(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: "GPV1.1".to_string(),
        schedule_json: build_compact_audit_schedule_json(tomorrow_epoch, "no"),
        ..ResolvedAddressScheduleEntry::default()
    };
    let e2 = ResolvedAddressScheduleEntry {
        entry_id: 2,
        captured_at_utc: Utc::now() - Duration::hours(1),
        region_id: "kyiv".to_string(),
        subscription_key: "S1".to_string(),
        city: String::new(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: "GPV1.1".to_string(),
        schedule_json: build_compact_audit_schedule_json(tomorrow_epoch, "yes"),
        ..ResolvedAddressScheduleEntry::default()
    };
    assert_eq!(
        resolve_replay_address_stream_id(&e1),
        resolve_replay_address_stream_id(&e2)
    );

    harness.ops_store.resolved_entries.lock().push(e1);
    harness.ops_store.resolved_entries.lock().push(e2);
    state.borrow_mut().persistent.subscriptions.insert(
        "S1".to_string(),
        make_subscription("S1", 9001, "9001", "Київ, Хрещатик 1", true),
    );

    // The replay guard reads the published snapshot, not the mutable fixture.
    state.borrow().publish_snapshot();

    // /schedaudit exports JSONL document + preview text
    assert!(
        handle_schedule_audit_command(&ports, &config, ADMIN_ID, ADMIN_ID, "50 sub=S1")
            .await
            .is_ok()
    );
    let audit_doc = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendDocument { file_name, bytes_len, .. }
                if file_name.ends_with(".jsonl") && *bytes_len > 50
        )
    });
    assert!(audit_doc);

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    // /schedreplay detects schedule change & renders PNG to target chat
    assert!(handle_schedule_replay_command(
        ctx,
        ADMIN_ID,
        ADMIN_ID,
        "50 sub=S1 chat=-100888 thread=5"
    )
    .await
    .is_ok());

    let replay_photo = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendPhoto { chat_id, caption, lane: SendLane::Background, .. }
                if chat_id == "-100888" && !caption.contains("Хрещатик")
        )
    });
    assert!(replay_photo);

    // /schedbackfill_cancel dry=1 detects cancellation (no -> yes) without notifying subscriber
    assert!(handle_schedule_backfill_cancel_command(
        &state,
        &ports,
        &config,
        ADMIN_ID,
        ADMIN_ID,
        "days=1 sub=S1 dry=1"
    )
    .await
    .is_ok());

    let backfill_summary = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == &ADMIN_ID.to_string()
                    && text.contains("Знайдено подій скасування: 1")
                    && text.contains("Кандидатів до відправки: 1")
        )
    });
    assert!(backfill_summary);
}

#[tokio::test]
async fn admin_compact_callbacks_private_chat_guard_and_historical_replay() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, admin) = new_runtime();

    let long_sub_id = "SUB_0123456789ABCDEF0123456789ABCDEF";
    state.borrow_mut().persistent.subscriptions.insert(
        long_sub_id.to_string(),
        make_subscription(long_sub_id, 4242, "4242", "Київ, <Хрещатик> & 1", true),
    );

    let ctx = AdminContext {
        state: &state,
        admin: &admin,
        ports: &ports,
        config: &config,
    };

    // Admin callback from a shared group chat is rejected even when user_id == ADMIN_ID.
    let group_cb = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: -100555,
            user_id: ADMIN_ID,
            callback_message_id: 10,
            callback_id: "cb-group",
            callback_data: Some("admin:users:0"),
        },
    )
    .await;
    assert!(matches!(group_cb, Ok(AdminCallbackOutcome::Unauthorized)));

    // Opening user 4242 emits <=64-byte compact utoggle callback and round-trips toggle.
    let open = handle_admin_callback(
        ctx,
        &handle,
        AdminCallbackRequest {
            chat_id: ADMIN_ID,
            user_id: ADMIN_ID,
            callback_message_id: 20,
            callback_id: "cb-open-long",
            callback_data: Some("admin:open:4242|0"),
        },
    )
    .await;
    assert!(matches!(open, Ok(AdminCallbackOutcome::Handled)));

    let toggle_cb = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .find_map(|c| match c {
            RecordedTelegramCall::EditInlineKeyboard { text, rows, .. } => {
                assert!(text.contains("&lt;Хрещатик&gt; &amp; 1"));
                rows.into_iter().flatten().find_map(|b| match b {
                    InlineButton::Callback { data, .. } if data.starts_with("admin:utoggle:") => {
                        Some(data)
                    }
                    _ => None,
                })
            }
            _ => None,
        });
    assert!(toggle_cb.as_ref().is_some_and(|d| d.len() <= 64));
    if let Some(data) = toggle_cb {
        let toggled = handle_admin_callback(
            ctx,
            &handle,
            AdminCallbackRequest {
                chat_id: ADMIN_ID,
                user_id: ADMIN_ID,
                callback_message_id: 20,
                callback_id: "cb-toggle-long",
                callback_data: Some(&data),
            },
        )
        .await;
        assert!(matches!(toggled, Ok(AdminCallbackOutcome::Handled)));
        assert!(!state.borrow().persistent.subscriptions[long_sub_id].enabled);
    }

    // Historical replay change detection evaluates slot relevance at captured_at_utc, not now_utc.
    let tz = config.time_zone();
    let past_day = Utc::now().with_timezone(&tz).date_naive() - Duration::days(3);
    let past_day_epoch = local_day_epoch(past_day, tz);
    let captured_base = DateTime::<Utc>::from_timestamp(past_day_epoch + 3600, 0)
        .unwrap_or_else(|| Utc::now() - Duration::days(3));
    let hist_prev = ResolvedAddressScheduleEntry {
        entry_id: 10,
        captured_at_utc: captured_base,
        region_id: "kyiv".to_string(),
        subscription_key: long_sub_id.to_string(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: "GPV1.1".to_string(),
        schedule_json: build_compact_audit_schedule_json(past_day_epoch, "yes"),
        ..ResolvedAddressScheduleEntry::default()
    };
    let hist_curr = ResolvedAddressScheduleEntry {
        entry_id: 11,
        captured_at_utc: captured_base + Duration::minutes(15),
        region_id: "kyiv".to_string(),
        subscription_key: long_sub_id.to_string(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: "GPV1.1".to_string(),
        schedule_json: build_compact_audit_schedule_json(past_day_epoch, "no"),
        ..ResolvedAddressScheduleEntry::default()
    };
    let (changes, failures) =
        crate::admin::detect_replay_changes(&[hist_prev, hist_curr], tz, Utc::now());
    assert_eq!(failures, 0);
    assert_eq!(changes.len(), 1);
}

#[tokio::test]
async fn admin_audience_skips_private_get_chat_and_negative_caches_failures_within_ttl() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, admin) = new_runtime();

    {
        let mut st = state.borrow_mut();
        // 5 private chats -> must resolve locally with 0 Telegram API calls.
        for i in 1..=5_i64 {
            let sub = make_subscription(
                &format!("SPRIV{i}"),
                7000 + i,
                &(7000 + i).to_string(),
                "Київ, 1",
                true,
            );
            st.persistent
                .subscriptions
                .insert(sub.subscription_id.clone(), sub);
        }
        // 1 healthy public channel, 1 dead/kicked channel, 1 channel where member_count fails.
        for (sid, cid) in [
            ("SCHAN_OK", "-100111"),
            ("SCHAN_DEAD", "-100222"),
            ("SCHAN_NOCNT", "-100333"),
        ] {
            let sub = make_subscription(sid, 7001, cid, "Київ, 2", true);
            st.persistent
                .subscriptions
                .insert(sub.subscription_id.clone(), sub);
        }
    }

    harness.telegram.chats.lock().insert(
        "-100111".to_string(),
        TelegramChatInfo {
            success: true,
            chat_id: Some("-100111".to_string()),
            chat_type: Some("channel".to_string()),
            title: Some("Healthy Channel".to_string()),
            username: Some("healthy_chan".to_string()),
            is_forum: None,
            error_text: None,
            status_code: Some(200),
        },
    );
    harness.telegram.chats.lock().insert(
        "-100222".to_string(),
        TelegramChatInfo {
            success: false,
            chat_id: None,
            chat_type: None,
            title: None,
            username: None,
            is_forum: None,
            error_text: Some("Forbidden: bot was kicked".to_string()),
            status_code: Some(403),
        },
    );
    harness.telegram.chats.lock().insert(
        "-100333".to_string(),
        TelegramChatInfo {
            success: true,
            chat_id: Some("-100333".to_string()),
            chat_type: Some("channel".to_string()),
            title: Some("No Count Channel".to_string()),
            username: None,
            is_forum: None,
            error_text: None,
            status_code: Some(200),
        },
    );
    harness.telegram.chat_member_counts.lock().insert(
        "-100333".to_string(),
        dtek_core::models::TelegramChatMemberCountInfo {
            success: false,
            member_count: None,
            error_text: Some("Bad Request: chat not found".to_string()),
            status_code: Some(400),
        },
    );

    let totals1 = build_admin_audience_totals(&state, &admin, &ports, &config).await;
    assert_eq!(totals1.private_chats, 5);
    assert_eq!(totals1.channel_chats, 2);
    assert_eq!(totals1.channel_audience, 10);
    assert_eq!(totals1.chats_with_failed_stats, 2); // -100222 failed getChat + -100333 failed member_count
    assert_eq!(totals1.total_audience, 15);

    // Private chats must never trigger getChat or getChatMemberCount.
    let first_get_chats = harness.telegram.get_chat_calls.lock().clone();
    assert_eq!(first_get_chats.len(), 3);
    assert!(!first_get_chats.iter().any(|c| !c.starts_with('-')));

    // Second open within TTL: ALL entries (including failed -100222 and no-count -100333) are cached -> 0 calls!
    harness.telegram.get_chat_calls.lock().clear();
    harness.telegram.get_chat_member_count_calls.lock().clear();
    let totals2 = build_admin_audience_totals(&state, &admin, &ports, &config).await;
    assert_eq!(totals2, totals1);
    assert!(harness.telegram.get_chat_calls.lock().is_empty());
    assert!(harness.telegram.get_chat_member_count_calls.lock().is_empty());

    // Simulate TTL expiry on healthy channel -100111 followed by transient getChat failure:
    // must keep last known good member_count (10) and advance fetched_at_utc so next click doesn't retry.
    {
        let mut st = state.borrow_mut();
        if let Some(entry) = st.admin_chat_insights.get_mut("-100111") {
            entry.fetched_at_utc = Utc::now() - Duration::minutes(20);
        }
    }
    harness.telegram.chats.lock().insert(
        "-100111".to_string(),
        TelegramChatInfo {
            success: false,
            chat_id: None,
            chat_type: None,
            title: None,
            username: None,
            is_forum: None,
            error_text: Some("Transient timeout".to_string()),
            status_code: Some(504),
        },
    );

    let totals3 = build_admin_audience_totals(&state, &admin, &ports, &config).await;
    assert_eq!(totals3.channel_audience, 10);
    assert_eq!(harness.telegram.get_chat_calls.lock().len(), 1);

    // Next click immediately after transient failure must NOT retry -100111 again within TTL.
    harness.telegram.get_chat_calls.lock().clear();
    let totals4 = build_admin_audience_totals(&state, &admin, &ports, &config).await;
    assert_eq!(totals4.channel_audience, 10);
    assert!(harness.telegram.get_chat_calls.lock().is_empty());
}

#[tokio::test]
async fn pending_broadcast_ignores_text_when_not_awaiting_and_cancel_backfill_skips_cross_group() {
    let (state, _handle, admin) = new_runtime();
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();

    // Pending broadcast in confirmation stage (`awaiting_text == false`) must NOT hijack plain text.
    state.borrow_mut().pending_admin_broadcasts.insert(
        ADMIN_ID,
        PendingAdminBroadcastState {
            message_text: "Original draft".to_string(),
            awaiting_text: false,
            created_at_utc: Utc::now(),
        },
    );
    let intercepted = try_handle_pending_broadcast_input(
        &state,
        &admin,
        &ports,
        &config,
        ADMIN_ID,
        ADMIN_ID,
        "Unrelated text",
    )
    .await;
    assert!(matches!(intercepted, Ok(false)));
    assert_eq!(
        state.borrow().pending_admin_broadcasts[&ADMIN_ID].message_text,
        "Original draft"
    );

    // Cross-group adjacent entries must not synthesize a schedule cancellation diff.
    let base_ts = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let day = local_day_epoch(
        base_ts.with_timezone(&chrono_tz::Europe::Kyiv).date_naive(),
        chrono_tz::Europe::Kyiv,
    );
    let make_sched = |group: &str, has_outage: bool| {
        let slot = if has_outage { "no" } else { "yes" };
        let mut day_slots = serde_json::Map::new();
        for hour in 1..=24 {
            day_slots.insert(
                hour.to_string(),
                serde_json::Value::String(slot.to_string()),
            );
        }
        let mut day_schedules = serde_json::Map::new();
        day_schedules.insert(day.to_string(), serde_json::Value::Object(day_slots));
        serde_json::json!({
            "groupKey": group,
            "groupLabel": group,
            "todayEpoch": day,
            "daySchedules": day_schedules
        })
        .to_string()
    };
    let entries = vec![
        ResolvedAddressScheduleEntry {
            entry_id: 1,
            captured_at_utc: base_ts,
            region_id: "kyiv".to_string(),
            city: String::new(),
            street: "Хрещатик".to_string(),
            house: "1".to_string(),
            group_key: "GPV1.1".to_string(),
            schedule_json: make_sched("GPV1.1", true),
            ..ResolvedAddressScheduleEntry::default()
        },
        ResolvedAddressScheduleEntry {
            entry_id: 2,
            captured_at_utc: base_ts + Duration::minutes(1),
            region_id: "kyiv".to_string(),
            city: String::new(),
            street: "Хрещатик".to_string(),
            house: "1".to_string(),
            group_key: "GPV2.1".to_string(),
            schedule_json: make_sched("GPV2.1", false),
            ..ResolvedAddressScheduleEntry::default()
        },
    ];
    let (found, parse_failures) = super::replay::try_find_latest_schedule_cancellation_change(
        &entries,
        base_ts - Duration::hours(1),
        chrono_tz::Europe::Kyiv,
        base_ts + Duration::minutes(2),
    );
    assert_eq!(parse_failures, 0);
    assert!(
        found.is_none(),
        "cross-group adjacent audit rows must not synthesize a cancellation diff"
    );
}
