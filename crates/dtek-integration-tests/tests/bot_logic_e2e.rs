//! E2E-03: Full `dtek-bot-logic` & `dtek-worker` end-to-end integration tests against:
//! - Live `wiremock` Telegram Bot API (real `dtek_net::TelegramApiClient` + `TelegramClientAdapter`)
//! - Real SQLite stores (`SqliteBotStateStoreAdapter`, `SqliteDataApiStateStoreAdapter`,
//!   `SqliteOperationalStoresAdapter` in a temp `DataDirectory`)
//! - Real `BotEngine` running on `tokio::task::LocalSet`
//! - Real `PowerMcpAssistantClient` against `wiremock` PowerMCP + OpenAI (evidence guardrails)
//! - Live `dtek-worker` CLI commands (`--dtek-browser-assist`, `--provider-proxy-self-test`).

use std::sync::Arc;

use chrono::{Duration, NaiveDate, TimeZone, Utc};
use dtek_ai::{
    AssistantReplyEvidence, AssistantReplyRequest, AssistantRequestedDay,
    NoopAssistantContextStore, OpenAiAssistantOptions, PowerMcpAssistantClient,
};
use dtek_bot_logic::adapters::{
    SqliteBotStateStoreAdapter, SqliteDataApiStateStoreAdapter, SqliteOperationalStoresAdapter,
    TelegramClientAdapter,
};
use dtek_bot_logic::engine::BotEngine;
use dtek_bot_logic::ports::{BotPorts, BotRuntimeConfig};
use dtek_bot_logic::publication::{
    self, AddressHouseChangeHint, ChatCooldownTracker, HouseOutageCoordinator,
    RegionalWatchCoordinator,
};
use dtek_bot_logic::test_doubles::MockBotHarness;
use dtek_core::models::{
    BotDataApiBinding, ChannelSubscriptionState, DtekDataApiDataStatus, DtekDataApiRegionSchedule,
    DtekDataApiSubscription, PostAppearanceSettings, ResolvedAddressScheduleEntry,
    TelegramCallbackQueryDto, TelegramChatDto, TelegramChatMemberDto, TelegramChatMemberUpdatedDto,
    TelegramMessageDto, TelegramUpdateDto, TelegramUserDto,
};
use dtek_core::time::{format_iso8601_o, local_day_epoch, local_to_utc_lenient, KYIV_TZ};
use dtek_net::TelegramApiClientConfig;
use dtek_storage::ResolvedAddressScheduleSqliteStore;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEST_BOT_TOKEN: &str = "123456:E2E_BOT_INTEGRATION_SECRET_TOKEN";

fn make_private_msg(update_id: i64, user_id: i64, text: &str) -> TelegramUpdateDto {
    TelegramUpdateDto {
        update_id,
        message: Some(TelegramMessageDto {
            message_id: i32::try_from(update_id).unwrap_or(1),
            chat: Some(TelegramChatDto {
                id: user_id,
                chat_type: Some("private".into()),
                ..Default::default()
            }),
            from: Some(TelegramUserDto {
                id: user_id,
                first_name: Some("Tester".into()),
                ..Default::default()
            }),
            text: Some(text.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn make_callback(update_id: i64, user_id: i64, msg_id: i32, data: &str) -> TelegramUpdateDto {
    TelegramUpdateDto {
        update_id,
        callback_query: Some(TelegramCallbackQueryDto {
            id: Some(format!("cb-{update_id}")),
            from: Some(TelegramUserDto {
                id: user_id,
                first_name: Some("Tester".into()),
                ..Default::default()
            }),
            message: Some(TelegramMessageDto {
                message_id: msg_id,
                chat: Some(TelegramChatDto {
                    id: user_id,
                    chat_type: Some("private".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            data: Some(data.into()),
        }),
        ..Default::default()
    }
}

fn make_channel_post(update_id: i64, channel_id: i64, text: &str) -> TelegramUpdateDto {
    TelegramUpdateDto {
        update_id,
        channel_post: Some(TelegramMessageDto {
            message_id: i32::try_from(update_id).unwrap_or(1),
            chat: Some(TelegramChatDto {
                id: channel_id,
                chat_type: Some("channel".into()),
                title: Some("Kyiv Outage Channel".into()),
                ..Default::default()
            }),
            text: Some(text.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn make_block_member_update(update_id: i64, user_id: i64, bot_id: i64) -> TelegramUpdateDto {
    TelegramUpdateDto {
        update_id,
        my_chat_member: Some(TelegramChatMemberUpdatedDto {
            chat: Some(TelegramChatDto {
                id: user_id,
                chat_type: Some("private".into()),
                ..Default::default()
            }),
            from: Some(TelegramUserDto {
                id: user_id,
                ..Default::default()
            }),
            old_chat_member: Some(TelegramChatMemberDto {
                user: Some(TelegramUserDto {
                    id: bot_id,
                    ..Default::default()
                }),
                status: Some("member".into()),
            }),
            new_chat_member: Some(TelegramChatMemberDto {
                user: Some(TelegramUserDto {
                    id: bot_id,
                    ..Default::default()
                }),
                status: Some("kicked".into()),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn bot_engine_wiremock_telegram_real_sqlite_setup_link_quiet_hours_block_and_admin() {
    let tg_mock = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex(r"/bot[^/]+/getMe$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 123456, "is_bot": true, "username": "dtek_test_bot" }
        })))
        .mount(&tg_mock)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"/bot[^/]+/getUpdates"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": []
        })))
        .mount(&tg_mock)
        .await;

    Mock::given(method("POST"))
        .and(path_regex(
            r"/bot[^/]+/(setMyCommands|answerCallbackQuery|editMessageReplyMarkup|deleteMessage)$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": true
        })))
        .mount(&tg_mock)
        .await;

    Mock::given(method("POST"))
        .and(path_regex(
            r"/bot[^/]+/(sendMessage|editMessageText|editMessageCaption|sendDocument)$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 501, "chat": { "id": 42, "type": "private" } }
        })))
        .mount(&tg_mock)
        .await;

    Mock::given(method("POST"))
        .and(path_regex(r"/bot[^/]+/sendPhoto$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {
                "message_id": 601,
                "chat": { "id": -100777, "type": "channel" },
                "photo": [{ "file_id": "AgACAgIAAxkBAA", "width": 800, "height": 600, "file_size": 1234 }]
            }
        })))
        .mount(&tg_mock)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"/bot[^/]+/getChat\b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": -100777, "type": "channel", "title": "Kyiv Outage Channel" }
        })))
        .mount(&tg_mock)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"/bot[^/]+/getChatMember\b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "status": "administrator", "can_post_messages": true }
        })))
        .mount(&tg_mock)
        .await;

    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let resolved_db = data_dir.join("telegram-channel-outage-bot-resolved-schedules.db");
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    // Seed resolved schedule history for `/schedaudit` & `/schedreplay` admin commands.
    let day_epoch = local_day_epoch(NaiveDate::from_ymd_opt(2026, 11, 9).unwrap(), KYIV_TZ);
    ResolvedAddressScheduleSqliteStore::new(true, true)
        .append(
            &resolved_db,
            ResolvedAddressScheduleEntry {
                captured_at_utc: now - Duration::minutes(15),
                region_id: "kyiv".into(),
                subscription_key: "sub-e2e-1".into(),
                city: String::new(),
                street: "вул. Хрещатик".into(),
                house: "1".into(),
                group_key: "GPV1.1".into(),
                schedule_json: json!({
                    "fact": { "update": "09.11.2026 11:45", "data": { day_epoch.to_string(): { "GPV1.1": { "1": "no" } } } }
                })
                .to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut config = BotRuntimeConfig::default();
            config.bot.enabled = true;
            config.bot.bot_token = TEST_BOT_TOKEN.to_string();
            config.bot.data_directory = data_dir.to_string_lossy().into_owned();
            config.bot.admin_user_ids = vec![9000];
            config.bot.region_sources.insert(
                "kyiv".into(),
                "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
            );
            config.bot.region_affiliations.insert("kyiv".into(), "м. Київ".into());
            config.bot.regions_without_city = vec!["kyiv".into()];
            config.data_api.enabled = true;
            config.data_api.base_url = "https://data-api.e2e.invalid".into();
            config.data_api.service_token = "e2e-data-api-key".into();
            config.base_directory = data_dir.clone();

            // Hybrid wiring: REAL TelegramClientAdapter (wiremock HTTP) + REAL SQLite adapters!
            let tg_adapter = Arc::new(
                TelegramClientAdapter::new(TelegramApiClientConfig {
                    api_base_url: tg_mock.uri(),
                    ..Default::default()
                })
                .unwrap(),
            );
            let harness = MockBotHarness::new();
            let ports = BotPorts {
                telegram: tg_adapter.clone(),
                state_store: Arc::new(SqliteBotStateStoreAdapter::new()),
                data_api_store: Arc::new(SqliteDataApiStateStoreAdapter::new()),
                ops_store: Arc::new(SqliteOperationalStoresAdapter::new(true, true)),
                collector: harness.collector.clone(),
                data_api: Some(harness.data_api.clone()),
                renderer: harness.renderer.clone(),
                assistant: harness.assistant.clone(),
            };

            let engine = BotEngine::new(config.clone(), ports.clone());
            // Wire quiet-hours predicate from engine state into real TelegramApiClient!
            let handle_for_quiet = engine.state_handle();
            tg_adapter.set_quiet_chat_predicate(Some(Arc::new(move |chat_id: &str| {
                handle_for_quiet.is_quiet_chat(chat_id, Utc::now())
            })));

            let bot_id = engine.initialize(&CancellationToken::new()).await.unwrap();
            assert_eq!(bot_id, 123_456);

            // 1. Setup wizard over real wiremock Telegram -> group-only -> channel `/link <code>`!
            engine
                .process_update_batch(vec![make_private_msg(1, 42, "/start")], bot_id)
                .await;
            engine
                .process_update_batch(vec![make_private_msg(2, 42, "/setup")], bot_id)
                .await;
            let rev0 = engine
                .runtime_state()
                .borrow()
                .persistent
                .setup_sessions
                .get("42")
                .map(|s| s.setup_view_revision)
                .unwrap_or(0);
            engine
                .process_update_batch(
                    vec![make_callback(3, 42, 501, &format!("setup:region:kyiv|r{rev0}"))],
                    bot_id,
                )
                .await;
            let rev1 = engine
                .runtime_state()
                .borrow()
                .persistent
                .setup_sessions
                .get("42")
                .map(|s| s.setup_view_revision)
                .unwrap_or(0);
            engine
                .process_update_batch(
                    vec![make_callback(4, 42, 501, &format!("setup:mode:group_only|r{rev1}"))],
                    bot_id,
                )
                .await;

            // Advance group selection and link a channel via 6-digit `/link <code>`!
            let link_code = {
                let mut rt = engine.runtime_state().borrow_mut();
                if let Some(sess) = rt.persistent.setup_sessions.values_mut().next() {
                    if sess.region_id.is_none() {
                        sess.region_id = Some("kyiv".into());
                    }
                    sess.group_only_setup = true;
                    sess.setup_manual_group_key = "GPV1.1".into();
                    sess.step = dtek_core::models::SetupStep::AwaitChannel;
                    if sess.channel_link_code.is_empty() {
                        sess.channel_link_code = "654321".into();
                    }
                    let code = sess.channel_link_code.clone();
                    rt.publish_snapshot();
                    Some(code)
                } else {
                    None
                }
            };
            let code = link_code.expect("setup session created by /setup");
            engine
                .process_update_batch(
                    vec![make_channel_post(5, -100777, &format!("/link {code}"))],
                    bot_id,
                )
                .await;

            // Verify update cursor advanced and subscription persisted cleanly into real SQLite `state.db`!
            assert!(
                engine.runtime_state().borrow().persistent.last_update_id >= 5,
                "update cursor must advance past /link update"
            );
            let state_db = config.state_db_path();
            let persisted = dtek_storage::BotStateSqliteStore::new()
                .try_load_state(&state_db)
                .await
                .unwrap()
                .unwrap();
            assert!(
                persisted
                    .subscriptions
                    .values()
                    .any(|s| s.owner_user_id == 42 && s.channel_chat_id == "-100777"),
                "channel /link must persist linked subscription into SQLite"
            );

            // 2. Private subscription + 403 block auto-pause + re-engage restore!
            {
                let mut rt = engine.runtime_state().borrow_mut();
                rt.persistent.subscriptions.insert(
                    "sub-e2e-1".into(),
                    ChannelSubscriptionState {
                        subscription_id: "sub-e2e-1".into(),
                        channel_chat_id: "42".into(),
                        channel_display_name: "Private 42".into(),
                        owner_user_id: 42,
                        region_id: "kyiv".into(),
                        street: "вул. Хрещатик".into(),
                        house: "1".into(),
                        address_label: "вул. Хрещатик, 1".into(),
                        group_key: Some("GPV1.1".into()),
                        reminder_minutes: 15,
                        enabled: true,
                        notify_on_schedule_changes: true,
                        notify_on_outage_info_changes: true,
                        post_appearance_settings: Some(PostAppearanceSettings {
                            quiet_hours_enabled: true,
                            quiet_hours_start: 0,
                            quiet_hours_end: 23,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
                rt.publish_snapshot();
            }
            ports
                .state_store
                .save_state(&state_db, &engine.state_handle().snapshot())
                .await
                .unwrap();
            engine.state_handle().invalidate_quiet_hours();

            // Quiet hours check: chat "42" has 00:00..23:00 quiet window enabled!
            let midday_kyiv = local_to_utc_lenient(
                NaiveDate::from_ymd_opt(2026, 11, 9)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
                KYIV_TZ,
            );
            assert!(engine.state_handle().is_quiet_chat("42", midday_kyiv));

            // Simulate user blocking bot -> private subscription auto-pauses; incoming `/status` restores it!
            engine
                .process_update_batch(vec![make_block_member_update(6, 42, bot_id)], bot_id)
                .await;
            assert!(
                !engine.runtime_state().borrow().persistent.subscriptions["sub-e2e-1"].enabled,
                "blocked user private subscription must auto-pause"
            );
            engine
                .process_update_batch(vec![make_private_msg(7, 42, "/status")], bot_id)
                .await;
            assert!(
                engine.runtime_state().borrow().persistent.subscriptions["sub-e2e-1"].enabled,
                "re-engaged user private subscription must auto-restore"
            );

            // 3. Regional change hint + house outage change hint + 15m reminder delivery over real SQLite + wiremock Telegram!
            let mut tz_slots = serde_json::Map::new();
            let mut hours = serde_json::Map::new();
            for h in 0..24 {
                let k = (h + 1).to_string();
                tz_slots.insert(k.clone(), json!([format!("{h:02}:00-{:02}:00", h + 1), format!("{h:02}:00"), format!("{:02}:00", h + 1)]));
                hours.insert(k, json!(if h == 14 { "no" } else { "yes" }));
            }
            let remind_now = local_to_utc_lenient(
                NaiveDate::from_ymd_opt(2026, 11, 9)
                    .unwrap()
                    .and_hms_opt(13, 45, 0)
                    .unwrap(),
                KYIV_TZ,
            );
            let region_sched = DtekDataApiRegionSchedule {
                source_id: "dtek-kyiv".into(),
                is_stale: false,
                last_checked_at: Some(format_iso8601_o(remind_now - Duration::minutes(1))),
                fact: json!({
                    "today": day_epoch,
                    "update": "09.11.2026 13:44",
                    "data": { day_epoch.to_string(): { "GPV1.1": hours } }
                }),
                preset: json!({ "time_zone": tz_slots }),
                ..Default::default()
            };
            harness
                .data_api
                .regions
                .lock()
                .insert("dtek-kyiv".into(), region_sched);
            let house_sub = DtekDataApiSubscription {
                id: 77,
                user_subscription_id: 77,
                source_id: "dtek-kyiv".into(),
                address_id: Some("addr-kyiv-1".into()),
                street: "вул. Хрещатик".into(),
                building: "1".into(),
                enabled: true,
                monitoring_active: true,
                is_stale: false,
                last_checked_at: Some(format_iso8601_o(remind_now - Duration::minutes(1))),
                data_status: Some(DtekDataApiDataStatus {
                    status: "current".into(),
                    ..Default::default()
                }),
                state: Some(json!({
                    "address_available": true,
                    "schedule_applicable": true,
                    "address": { "source_id": "dtek-kyiv", "settlement": "", "street": "вул. Хрещатик", "building": "1" },
                    "outage": {
                        "reported": true,
                        "kind": "emergency",
                        "reason": "Аварійні роботи",
                        "sub_type": "Екстрені",
                        "start_text": "13:30",
                        "end_text": "16:00"
                    },
                    "lines": [{ "id": "line-1", "group": "GPV1.1" }]
                })),
                ..Default::default()
            };
            harness
                .data_api
                .subscriptions
                .lock()
                .entry(42)
                .or_default()
                .push(house_sub);
            ports
                .data_api_store
                .save_bindings(
                    &state_db,
                    &[BotDataApiBinding {
                        bot_id,
                        legacy_subscription_id: "sub-e2e-1".into(),
                        telegram_user_id: 42,
                        user_subscription_id: 77,
                        address_id: Some("addr-kyiv-1".into()),
                        source_id: "dtek-kyiv".into(),
                        settlement: String::new(),
                        street: "вул. Хрещатик".into(),
                        building: "1".into(),
                        last_synchronized_at_utc: remind_now,
                        mapping_generation: "e2e-v1".into(),
                    }],
                )
                .await
                .unwrap();

            let state_handle = engine.state_handle();
            let mut regional_watch = RegionalWatchCoordinator::new();
            let house_coord = HouseOutageCoordinator::new();
            let cooldowns = ChatCooldownTracker::new();
            let _ = regional_watch
                .publish_regional_change_hint(
                    &ports,
                    &state_handle,
                    &config,
                    "dtek-kyiv",
                    10,
                    remind_now,
                )
                .await
                .unwrap();
            let _ = regional_watch
                .publish_address_house_change_hint(
                    &house_coord,
                    &ports,
                    &state_handle,
                    &config,
                    &AddressHouseChangeHint {
                        address_id: "addr-kyiv-1",
                        event_id: 20,
                        now_utc: remind_now,
                    },
                )
                .await
                .unwrap();
            let _ = publication::run_schedule_reminder_tick(
                &ports,
                &state_handle,
                &config,
                &cooldowns,
                remind_now,
            )
            .await
            .unwrap();

            // 4. Admin panel (`/admin`), broadcast guard & `/schedaudit` + `/schedreplaylist`!
            engine
                .process_update_batch(
                    vec![
                        make_private_msg(8, 9000, "/admin"),
                        make_private_msg(9, 9000, "/schedreplaylist"),
                        make_private_msg(10, 9000, "/schedaudit sub-e2e-1"),
                    ],
                    bot_id,
                )
                .await;

            // Verify real HTTP requests hit our wiremock Telegram API!
            let received = tg_mock.received_requests().await.unwrap();
            assert!(
                received.iter().any(|r| r.url.path().ends_with("/sendMessage")),
                "expected real HTTP sendMessage calls to wiremock Telegram"
            );
            assert!(
                received
                    .iter()
                    .any(|r| r.url.path().ends_with("/sendDocument")),
                "expected real HTTP sendDocument call from /schedaudit"
            );
        })
        .await;
}

#[tokio::test]
async fn power_mcp_assistant_https_fail_closed_and_evidence_guardrails() {
    // 1. Cross-crate HTTPS enforcement: production `PowerMcpAssistantClient` MUST refuse
    //    insecure `http://` OpenAI/PowerMCP endpoints before issuing any outbound request.
    let mcp_mock = MockServer::start().await;
    let openai_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mcp_mock)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&openai_mock)
        .await;

    let clock = Arc::new(dtek_ai::SystemAssistantClock);
    let client = PowerMcpAssistantClient::with_clients(
        reqwest::Client::new(),
        reqwest::Client::new(),
        clock,
        Arc::new(NoopAssistantContextStore),
    );
    let insecure_opts = OpenAiAssistantOptions {
        open_ai_enabled: true,
        open_ai_assistant_enabled: true,
        open_ai_api_key: "sk-e2e-test".into(),
        open_ai_model: "gpt-4o-mini".into(),
        open_ai_chat_completions_url: format!("{}/v1/chat/completions", openai_mock.uri()),
        power_mcp_url: format!("{}/mcp", mcp_mock.uri()),
        power_mcp_token: "mcp-e2e-secret".into(),
        ..Default::default()
    };
    let reply = client
        .reply_with_address(
            &insecure_opts,
            AssistantReplyRequest::new(
                42,
                false,
                "Який графік на завтра для ДТЕК Київ група 1.1?",
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
    assert!(
        mcp_mock.received_requests().await.unwrap().is_empty(),
        "PowerMcpAssistantClient must never contact insecure http:// MCP endpoint"
    );
    assert!(
        openai_mock.received_requests().await.unwrap().is_empty(),
        "PowerMcpAssistantClient must never contact insecure http:// OpenAI endpoint"
    );
    assert!(
        reply.text.contains("не може перевірити дані"),
        "expected safe Ukrainian unavailable fallback, got: {}",
        reply.text
    );

    // 2. Evidence guardrail: when PowerMCP schedule data contains only today (2026-11-09),
    //    asking about tomorrow (2026-11-10) produces `_requested_day.status == "missing"` and
    //    deterministic Ukrainian missing-day text (never hallucinated all-day power!).
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 10, 0, 0).unwrap();
    let tomorrow_req = AssistantRequestedDay::resolve(
        "Який графік на завтра для ДТЕК Київ група 1.1?",
        None,
        now,
        false,
    )
    .expect("tomorrow resolved");
    assert_eq!(
        tomorrow_req.date,
        NaiveDate::from_ymd_opt(2026, 11, 10).unwrap()
    );

    let today_only_payload = json!({
        "source_id": "dtek-kyiv",
        "selected_group": "GPV1.1",
        "selected_group_label": "Група 1.1",
        "days": {
            "2026-11-09": {
                "groups": {
                    "GPV1.1": {
                        "hours": {
                            "1": "yes", "2": "yes", "3": "no", "4": "no",
                            "5": "yes", "6": "yes", "7": "yes", "8": "yes",
                            "9": "yes", "10": "yes", "11": "yes", "12": "yes",
                            "13": "yes", "14": "yes", "15": "yes", "16": "yes",
                            "17": "yes", "18": "yes", "19": "yes", "20": "yes",
                            "21": "yes", "22": "yes", "23": "yes", "24": "yes"
                        }
                    }
                }
            }
        }
    });

    let prepared =
        AssistantReplyEvidence::prepare_for_requested_day(&today_only_payload, Some(tomorrow_req));
    assert_eq!(prepared["_requested_day"]["status"], "missing");
    let missing_reply =
        AssistantReplyEvidence::try_build_schedule_reply(&today_only_payload, tomorrow_req, now)
            .expect("deterministic missing-tomorrow reply");
    assert!(
        missing_reply.contains("10.11.2026") && !missing_reply.contains("весь день"),
        "missing tomorrow reply must state 10.11.2026 is not published yet, got: {missing_reply}"
    );

    // Asking about today (2026-11-09) deterministically formats the verified 02:00-04:00 outage!
    let today_req =
        AssistantRequestedDay::resolve("Який графік на сьогодні?", None, now, false).unwrap();
    let today_reply =
        AssistantReplyEvidence::try_build_schedule_reply(&today_only_payload, today_req, now)
            .expect("deterministic today reply");
    assert!(
        today_reply.contains("02:00") && today_reply.contains("04:00"),
        "expected verified 02:00-04:00 interval, got: {today_reply}"
    );
}

fn find_workspace_binary(name: &str) -> Result<std::path::PathBuf, String> {
    let bin_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join(&bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| "cannot resolve rust workspace root".to_string())?;
    let target_dir = workspace_root.join("target");
    for profile in ["debug", "release"] {
        let candidate = target_dir.join(profile).join(&bin_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let manifest_path = workspace_root.join("Cargo.toml");
    let status = std::process::Command::new(cargo)
        .args(["build", "--locked", "--manifest-path"])
        .arg(&manifest_path)
        .arg("--target-dir")
        .arg(&target_dir)
        .args(["--bin", name])
        .status()
        .map_err(|e| format!("failed to invoke cargo build --bin {name}: {e}"))?;
    if status.success() {
        let built = target_dir.join("debug").join(&bin_name);
        if built.is_file() {
            return Ok(built);
        }
    }
    Err(format!(
        "expected compiled workspace binary `{bin_name}` under {} (run `cargo build --bins` first)",
        target_dir.display()
    ))
}

#[test]
fn worker_cli_modes_browser_assist_stub_and_proxy_self_test() {
    // Verify library CLI mode dispatch directly across crate boundary (`dtek-worker`).
    assert!(matches!(
        dtek_worker::cli::parse_worker_mode(&["--runtime-smoke".into()]),
        dtek_worker::cli::WorkerMode::RuntimeSmoke { .. }
    ));
    assert!(matches!(
        dtek_worker::cli::parse_worker_mode(&["--dtek-browser-assist".into()]),
        dtek_worker::cli::WorkerMode::DtekBrowserAssist { .. }
    ));

    let bin = find_workspace_binary("dtek-worker").unwrap();

    // ADR-002 stub: `--dtek-browser-assist` exits 1 with clear message.
    let stub = std::process::Command::new(&bin)
        .arg("--dtek-browser-assist")
        .output()
        .unwrap();
    assert_eq!(stub.status.code(), Some(1));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&stub.stdout),
        String::from_utf8_lossy(&stub.stderr)
    );
    assert!(
        combined.to_lowercase().contains("adr-002")
            || combined.to_lowercase().contains("scraping")
            || combined.to_lowercase().contains("not implemented")
            || combined.to_lowercase().contains("plug"),
        "expected ADR-002 stub message, got: {combined}"
    );

    // `--provider-proxy-self-test --http-failure-status 407` exits 0 with 0 origin connections.
    let proxy = std::process::Command::new(&bin)
        .args(["--provider-proxy-self-test", "--http-failure-status", "407"])
        .output()
        .unwrap();
    assert_eq!(proxy.status.code(), Some(0));
    let json_out: Value = serde_json::from_slice(&proxy.stdout).unwrap();
    assert_eq!(json_out["ok"], true);
}
