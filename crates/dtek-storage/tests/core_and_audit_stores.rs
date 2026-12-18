use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, TimeZone, Utc};
use dtek_core::models::{
    AssistantAddressCandidate, AssistantGroupCandidate, BotDataApiBinding, BotDataApiBindingParity,
    BotDataApiBootstrapPhase, BotDataApiTelegramTransition, BotPersistentState,
    ChannelSubscriptionState, DataApiSnapshotObservation, DayMessageState, HouseOutageObservation,
    HouseOutageTargetReservation, PostAppearanceSettings, ResolvedAddressScheduleEntry,
    ScheduleDeliveryRecipientKey, ScheduleReminderOccurrence, SetupSessionState, SetupStep,
    SetupWebAppPreferences, SourceSyncRegionState, SubscriptionChangeHistoryItem,
    UserPreferencesState, WebAppSubmissionReceipt,
};
use dtek_storage::dotnet_compat::sha256_hex_lower;
use dtek_storage::sqlite::open_rw_create;
use dtek_storage::{
    AssistantConversationContextStore, AssistantStoredContext, BotDataApiStateStore,
    BotStateSqliteStore, DataApiChangeCursor, DataApiChangeHint, DataApiChangePage,
    HouseOutageNotificationStore, HouseOutageObserveRequest, InteractiveSyncJob,
    ObserveDeliveryRequest, ObserveReferenceScheduleRequest, RecordDeferredDelivery,
    RecordRecipientOutcome, ResolvedAddressScheduleReadStore, ResolvedAddressScheduleSqliteStore,
    RetentionBatchOptions, SaveBindingReadinessRequest, ScheduleDeliveryMetricsStore,
    ScheduleReminderStore, StorageError,
};
use rusqlite::{params, TransactionBehavior};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration as StdDuration;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn ts(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
}

fn sample_binding(bot_id: i64, legacy_id: &str, address_id: Option<&str>) -> BotDataApiBinding {
    BotDataApiBinding {
        bot_id,
        legacy_subscription_id: legacy_id.to_owned(),
        telegram_user_id: 101,
        user_subscription_id: 11,
        address_id: address_id.map(str::to_owned),
        source_id: "dtek-kyiv".to_owned(),
        settlement: String::new(),
        street: "вул. Тестова".to_owned(),
        building: "1".to_owned(),
        last_synchronized_at_utc: ts(2026, 10, 16, 10, 0, 0),
        mapping_generation: String::new(),
    }
}

fn sample_state() -> BotPersistentState {
    let now = ts(2026, 10, 16, 10, 0, 0);
    let funnel = Uuid::new_v4().hyphenated().to_string();
    let mut state = BotPersistentState {
        last_update_id: 77,
        telegram_polling_stream_version: 2,
        ..BotPersistentState::default()
    };
    state.finished_ahead_update_ids.insert(80);
    state.finished_ahead_update_ids.insert(82);

    state.user_preferences.insert(
        "101".to_owned(),
        UserPreferencesState {
            advanced_menu_enabled: true,
            assistant_mode_enabled: true,
            widgets_beta_enabled: false,
            telegram_blocked_at_utc: Some(now),
            updated_at_utc: now,
        },
    );

    state.setup_sessions.insert(
        "101:101".to_owned(),
        SetupSessionState {
            user_id: 101,
            chat_id: 101,
            step: SetupStep::AwaitHouse,
            region_id: Some("kyiv".to_owned()),
            city: Some("Київ".to_owned()),
            street: Some("вул. Тестова".to_owned()),
            house: None,
            city_candidates: vec!["Київ".to_owned()],
            house_catalog: vec!["1".to_owned(), "2".to_owned()],
            web_app_preferences: Some(SetupWebAppPreferences {
                destination: "chat".to_owned(),
                notify_on_schedule_changes: true,
                notify_on_outage_info_changes: true,
                dtek_outage_emergency_only: Some(true),
                reminder_minutes: 15,
                delete_old_message_on_schedule_update: false,
                show_address_line: Some(true),
                custom_address_text: Some("Дім".to_owned()),
                pending_private_setup_fingerprint: Some("fp".to_owned()),
            }),
            assistant_funnel_id: Some(funnel.clone()),
            updated_at_utc: now,
            ..SetupSessionState::default()
        },
    );

    let mut day_messages = BTreeMap::new();
    day_messages.insert(
        "1711238400".to_owned(),
        DayMessageState {
            day_epoch: 1_711_238_400,
            message_id: 99,
            manual_reply_message_id: Some(100),
            content_hash: "content-hash".to_owned(),
            notification_hash: "schedule-hash".to_owned(),
            schedule_slots_summary: "10:00-12:00".to_owned(),
            pending_publish_operation_key: Some("pending-op".to_owned()),
            pending_publish_registered_at_utc: Some(now),
            advance_no_outages_notification_hash: Some(
                "advance-no-outages:schedule-hash".to_owned(),
            ),
            caption_hash: "99:ABC".to_owned(),
            caption_frame: "label".to_owned(),
            image_template_identity: "standard".to_owned(),
            published_schedule_halves_json: "[]".to_owned(),
            updated_at_utc: now,
            ..DayMessageState::default()
        },
    );

    state.subscriptions.insert(
        "sub-1".to_owned(),
        ChannelSubscriptionState {
            subscription_id: "sub-1".to_owned(),
            channel_chat_id: "-100123".to_owned(),
            message_thread_id: Some(5),
            message_thread_name: Some("Topic".to_owned()),
            channel_display_name: "My Channel".to_owned(),
            owner_user_id: 101,
            region_id: "kyiv".to_owned(),
            city: "Київ".to_owned(),
            street: "вул. Тестова".to_owned(),
            house: "1".to_owned(),
            address_label: "вул. Тестова, 1".to_owned(),
            group_key: Some("GPV1.1".to_owned()),
            reminder_minutes: 15,
            delete_old_message_on_schedule_update: true,
            enabled: true,
            created_at_utc: now,
            updated_at_utc: now,
            assistant_funnel_id: Some(funnel),
            post_appearance_settings: Some(PostAppearanceSettings {
                image_template_id: "dark".to_owned(),
                header_text: Some("Header".to_owned()),
                quiet_hours_enabled: true,
                ..PostAppearanceSettings::default()
            }),
            day_messages,
            change_history: vec![SubscriptionChangeHistoryItem {
                timestamp_utc: now,
                group_changed: false,
                schedule_changed: true,
                outage_info_changed: false,
                summary: "Updated".to_owned(),
            }],
            ..ChannelSubscriptionState::default()
        },
    );

    state.source_sync_regions.insert(
        "kyiv".to_owned(),
        SourceSyncRegionState {
            is_unavailable: true,
            last_error: Some("timeout".to_owned()),
            last_status_subscription_count: 1,
            ..SourceSyncRegionState::default()
        },
    );

    state
}

#[tokio::test]
async fn quiet_periods_survive_legacy_migration_sqlite_and_webapp_reads() {
    use dtek_core::models::QuietHoursRange;
    use dtek_storage::{PostAppearanceSettingsDto, PostSettingsLoadResult, PostSettingsStore};
    use serde_json::json;

    let tmp = TempDir::new().unwrap();
    let store = BotStateSqliteStore::new();
    let db = tmp.path().join("state.db");
    let legacy = tmp.path().join("state.json");
    let input = json!({"Subscriptions": {"sub": {
        "SubscriptionId": "sub",
        "OwnerUserId": 123,
        "ChannelChatId": "123",
        "PostAppearanceSettings": {
            "QuietHoursEnabled": true,
            "QuietHoursRanges": [{"Start": 21, "End": 6}, {"Start": 13, "End": 14}]
        }
    }}});
    std::fs::write(&legacy, input.to_string()).unwrap();
    let state = store
        .load_or_migrate_legacy_json(&db, &legacy)
        .await
        .unwrap()
        .unwrap();
    let settings = state.subscriptions["sub"]
        .post_appearance_settings
        .as_ref()
        .unwrap();
    assert_eq!(settings.quiet_hours_start, 21);
    assert_eq!(settings.quiet_hours_end, 6);
    assert_eq!(
        settings.quiet_ranges().collect::<Vec<_>>(),
        [(21, 6), (13, 14)]
    );
    let reloaded = store.try_load_state(&db).await.unwrap().unwrap();
    assert_eq!(
        reloaded.subscriptions["sub"]
            .post_appearance_settings
            .as_ref(),
        Some(settings)
    );
    let PostSettingsLoadResult::Success(info) =
        PostSettingsStore::new().load(&db, "sub").await.unwrap()
    else {
        panic!("missing subscription");
    };
    let wire = serde_json::to_value(&info.settings).unwrap();
    assert_eq!(wire["quietHoursEnabled"], true);
    assert_eq!(wire["quietHoursStart"], 21);
    assert_eq!(wire["quietHoursEnd"], 6);
    assert_eq!(
        wire["quietHoursRanges"],
        json!([{"start": 21, "end": 6}, {"start": 13, "end": 14}])
    );

    let dto: PostAppearanceSettingsDto = serde_json::from_value(json!({
        "quietHoursStart": 10,
        "quietHoursEnd": 11,
        "quietHoursRanges": [{"start": 20, "end": 9}, {"start": 9, "end": 11}]
    }))
    .unwrap();
    let mut settings = PostAppearanceSettings::from(dto);
    assert_eq!(
        (settings.quiet_hours_start, settings.quiet_hours_end),
        (20, 9)
    );
    settings.quiet_hours_ranges[0] = QuietHoursRange { start: 18, end: 7 };
    let dto = PostAppearanceSettingsDto::from(&settings);
    assert_eq!((dto.quiet_hours_start, dto.quiet_hours_end), (18, 7));
    assert_eq!(dto.quiet_hours_ranges, settings.quiet_hours_ranges);
    let old: PostAppearanceSettingsDto = serde_json::from_value(json!({
        "quietHoursStart": 23, "quietHoursEnd": 5
    }))
    .unwrap();
    let legacy = PostAppearanceSettings::from(old);
    assert_eq!(legacy.quiet_ranges().collect::<Vec<_>>(), [(23, 5)]);
}

#[tokio::test]
async fn upgrade_preserves_existing_messages_preferences_and_pending_changes() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    BotStateSqliteStore::new()
        .save_state(&db, &sample_state(), None)
        .await
        .unwrap();
    BotDataApiStateStore::new()
        .initialize_change_feed(&db)
        .await
        .unwrap();
    // Recreate the pre-upgrade schema and a settings object from the old Mini App.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            r#"ALTER TABLE setup_sessions DROP COLUMN setup_attempt_id;
               ALTER TABLE subscriptions DROP COLUMN setup_attempt_id;
               DROP TABLE setup_attempts;
               DROP TABLE queue_alerts;
               ALTER TABLE bot_change_inbox DROP COLUMN enqueued_at;
               INSERT INTO bot_change_inbox(scope,kind,target,version) VALUES('test','regional','kyiv',7);
               UPDATE subscriptions SET post_appearance_settings_json =
                 '{"imageTemplateId":"dark","quietHoursEnabled":true,"quietHoursStart":23,"quietHoursEnd":5}';"#,
        )
        .unwrap();

    for _ in 0..2 {
        let store = BotStateSqliteStore::new();
        let loaded = store.try_load_state(&db).await.unwrap().unwrap();
        let sub = &loaded.subscriptions["sub-1"];
        assert!(sub.delete_old_message_on_schedule_update);
        let day = &sub.day_messages["1711238400"];
        assert_eq!(day.message_id, 99);
        assert_eq!(day.manual_reply_message_id, Some(100));
        assert_eq!(
            day.pending_publish_operation_key.as_deref(),
            Some("pending-op")
        );
        let settings = sub.post_appearance_settings.as_ref().unwrap();
        assert_eq!(settings.image_template_id, "dark");
        assert_eq!(settings.quiet_ranges().collect::<Vec<_>>(), [(23, 5)]);
        assert!(!settings.show_change_intervals);
        assert_eq!(settings.emergency_delete_minutes, 0);
        assert!(settings.selected_group_keys.is_empty());
        BotDataApiStateStore::new()
            .initialize_change_feed(&db)
            .await
            .unwrap();
        ScheduleDeliveryMetricsStore::new()
            .initialize(&db)
            .await
            .unwrap();
        assert!(HouseOutageNotificationStore::new()
            .due_expiries(&db, 101, Utc::now())
            .await
            .unwrap()
            .is_empty());
        let conn = rusqlite::Connection::open(&db).unwrap();
        let version: i64 = conn
            .query_row(
                "SELECT version FROM bot_change_inbox WHERE target='kyiv'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, 7);
    }
}

#[tokio::test]
async fn bot_state_full_incremental_funnel_receipts_and_legacy_migrations() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    let store = BotStateSqliteStore::new();
    let mut state = sample_state();
    let now = ts(2026, 10, 16, 10, 0, 0);
    let funnel_uuid = Uuid::parse_str(
        state.subscriptions["sub-1"]
            .assistant_funnel_id
            .as_deref()
            .unwrap(),
    )
    .unwrap();

    // Receipt written atomically with state
    state.pending_web_app_receipts.insert(
        "101:launch1".to_owned(),
        WebAppSubmissionReceipt {
            user_id: 101,
            launch_id: "launch1".to_owned(),
            payload_hash: "ABCDEF".to_owned(),
            accepted_at_utc: Utc::now(),
        },
    );

    store.save_state(&db, &state, None).await.unwrap();
    let stats1 = store.last_save_statistics().unwrap();
    assert!(stats1.full);
    assert_eq!(stats1.subscriptions_written, 1);

    assert!(store
        .has_accepted_webapp_submission(&db, 101, "launch1", "ABCDEF")
        .await
        .unwrap());
    assert!(!store
        .has_accepted_webapp_submission(&db, 101, "launch1", "OTHER")
        .await
        .unwrap());

    // Incremental save with no subscription changes writes 0 subscriptions
    state.last_update_id = 78;
    store.save_state(&db, &state, None).await.unwrap();
    let stats2 = store.last_save_statistics().unwrap();
    assert!(!stats2.full);
    assert_eq!(stats2.subscriptions_written, 0);

    // Polling cursor fast-path
    state.last_update_id = 79;
    state.telegram_polling_stream_version = 3;
    state.finished_ahead_update_ids.insert(85);
    store
        .save_polling_cursor(&db, 79, 3, &state.finished_ahead_update_ids)
        .await
        .unwrap();
    let after_cursor = store.try_load_state(&db).await.unwrap().unwrap();
    assert_eq!(after_cursor.last_update_id, 79);
    assert_eq!(after_cursor.telegram_polling_stream_version, 3);
    assert!(after_cursor.finished_ahead_update_ids.contains(&85));

    // Mark assistant first delivery once; subsequent save_state must preserve it via COALESCE!
    assert!(store
        .try_mark_assistant_first_delivery(&db, "sub-1", funnel_uuid, now)
        .await
        .unwrap());
    assert!(!store
        .try_mark_assistant_first_delivery(&db, "sub-1", funnel_uuid, now + Duration::minutes(1))
        .await
        .unwrap());
    state.subscriptions.get_mut("sub-1").unwrap().enabled = false;
    store.save_state(&db, &state, None).await.unwrap();

    let loaded = store.try_load_state(&db).await.unwrap().unwrap();
    assert_eq!(loaded.last_update_id, 79);
    assert_eq!(loaded.telegram_polling_stream_version, 3);
    assert!(loaded.finished_ahead_update_ids.contains(&85));
    let sub = &loaded.subscriptions["sub-1"];
    assert!(!sub.enabled);
    assert_eq!(sub.assistant_first_delivery_at_utc, Some(now));
    assert_eq!(
        sub.post_appearance_settings
            .as_ref()
            .unwrap()
            .header_text
            .as_deref(),
        Some("Header")
    );
    assert_eq!(
        sub.day_messages["1711238400"]
            .pending_publish_operation_key
            .as_deref(),
        Some("pending-op")
    );
    assert_eq!(
        loaded.setup_sessions["101:101"].house_catalog,
        vec!["1", "2"]
    );
    assert_eq!(
        loaded.setup_sessions["101:101"]
            .web_app_preferences
            .as_ref()
            .unwrap()
            .reminder_minutes,
        15
    );
    let prefs = loaded.setup_sessions["101:101"]
        .web_app_preferences
        .as_ref()
        .unwrap();
    assert_eq!(prefs.show_address_line, Some(true));
    assert_eq!(prefs.custom_address_text.as_deref(), Some("Дім"));
    assert!(loaded.source_sync_regions["kyiv"].is_unavailable);

    // Failed Data API status transition validation rolls back entire state transaction!
    let mut bad_state = loaded.clone();
    bad_state.last_update_id = 9999;
    let bad_transition = BotDataApiTelegramTransition {
        bot_id: 111,
        telegram_user_id: 4_503_599_627_370_496, // >= 2^52 -> invalid!
        blocked: true,
        occurred_at_utc: now,
    };
    assert!(store
        .save_state(&db, &bad_state, Some(bad_transition))
        .await
        .is_err());
    let after_rollback = store.try_load_state(&db).await.unwrap().unwrap();
    assert_eq!(after_rollback.last_update_id, 79);

    // Legacy camelCase JSON file one-time migration
    let db2 = tmp.path().join("migrated.db");
    let legacy_json = tmp.path().join("telegram-channel-outage-bot-state.json");
    std::fs::write(
        &legacy_json,
        r#"{
            "lastUpdateId": 42,
            "subscriptions": {
                "legacy-sub": {
                    "subscriptionId": "legacy-sub",
                    "channelChatId": "-100999",
                    "channelDisplayName": "Legacy",
                    "ownerUserId": 7,
                    "regionId": "kyiv",
                    "city": "Київ",
                    "street": "Хрещатик",
                    "house": "1",
                    "addressLabel": "Хрещатик, 1",
                    "enabled": true,
                    "postAppearanceSettings": { "imageTemplateId": "minimal", "headerText": "Old" }
                }
            }
        }"#,
    )
    .unwrap();
    let migrated = store
        .load_or_migrate_legacy_json(&db2, &legacy_json)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(migrated.last_update_id, 42);
    assert_eq!(
        migrated.subscriptions["legacy-sub"]
            .post_appearance_settings
            .as_ref()
            .unwrap()
            .header_text
            .as_deref(),
        Some("Old")
    );
    // Verify it was persisted into SQLite tables
    let reloaded = store.try_load_state(&db2).await.unwrap().unwrap();
    assert_eq!(reloaded.last_update_id, 42);
    assert!(reloaded.subscriptions.contains_key("legacy-sub"));
}

#[tokio::test]
async fn bot_data_api_triggers_bootstrap_cutover_changefeed_notices_and_approvals() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    let api = "https://data.example.test/api/";
    let store = BotDataApiStateStore::new();
    let state_store = BotStateSqliteStore::new();
    let now = ts(2026, 10, 16, 10, 0, 0);

    // Atomic publication + binding populates mapping_generation via AFTER INSERT trigger!
    let saved_binding = state_store
        .save_publication_state(
            &db,
            &sample_state(),
            Some(sample_binding(111, "sub-1", Some("addr-1"))),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved_binding.mapping_generation.len(), 32);
    assert!(saved_binding
        .mapping_generation
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));

    // Bootstrap lifecycle
    let cp = store
        .get_or_create_bootstrap(&db, api, 111, "{\"owners\":[]}".to_owned(), now)
        .await
        .unwrap();
    assert_eq!(cp.phase, BotDataApiBootstrapPhase::Pending);
    assert_eq!(cp.api_base_url, "https://data.example.test/api");
    let cp = store.mark_bootstrap_submission(&db, cp, now).await.unwrap();
    assert_eq!(cp.submission_attempts, 1);
    let cp = store
        .complete_bootstrap_registration(&db, cp, vec![saved_binding.clone()], now)
        .await
        .unwrap();
    assert_eq!(cp.phase, BotDataApiBootstrapPhase::Registered);

    // Cutover readiness + activation
    let fp = "a".repeat(64);
    assert!(store
        .save_binding_readiness(
            &db,
            SaveBindingReadinessRequest {
                api_base_url: api.to_owned(),
                expected_binding: saved_binding.clone(),
                configuration_fingerprint: fp.clone(),
                ready: true,
                reason: "parity_verified".to_owned(),
                checked_at_utc: now,
                parity: Some(BotDataApiBindingParity {
                    group_matched: Some(true),
                    outage_matched: Some(true),
                    today_matched: Some(true),
                    tomorrow_matched: Some(true),
                }),
            },
        )
        .await
        .unwrap());
    let activated = store
        .activate_binding(&db, cp.clone(), saved_binding.clone(), fp.clone(), now)
        .await
        .unwrap()
        .unwrap();
    assert!(activated.activated_at_utc.is_some());

    // Automatic-group cutover preservation + interactive sync job in one state transaction
    let new_fp = "b".repeat(64);
    state_store
        .save_automatic_group_state(
            &db,
            &sample_state(),
            Some(activated),
            Some(new_fp.clone()),
            InteractiveSyncJob {
                key: "sub:sub-1".to_owned(),
                owner_user_id: 101,
                reply_chat_id: 101,
                subscription_id: Some("sub-1".to_owned()),
                target_fingerprint: None,
                initial_publication: false,
                kind: "auto".to_owned(),
                attempts: 0,
                previous_group_key: None,
            },
        )
        .await
        .unwrap();
    let cutovers = store.get_binding_cutovers(&db, api, 111).await.unwrap();
    assert_eq!(cutovers.len(), 1);
    assert_eq!(cutovers[0].configuration_fingerprint, new_fp);

    // Backfilling a previously NULL address_id MUST preserve active cutover & mapping_generation!
    let mut null_addr_binding = sample_binding(111, "sub-backfill", None);
    store.put_binding(&db, null_addr_binding.clone()).await.unwrap();
    let saved_null = store
        .get_bindings(&db, 111)
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.legacy_subscription_id == "sub-backfill")
        .unwrap();
    let bf_fp = "b".repeat(64);
    assert!(store
        .save_binding_readiness(
            &db,
            SaveBindingReadinessRequest {
                api_base_url: api.to_owned(),
                expected_binding: saved_null.clone(),
                configuration_fingerprint: bf_fp.clone(),
                ready: true,
                reason: "parity_verified".to_owned(),
                checked_at_utc: now,
                parity: Some(BotDataApiBindingParity::default()),
            },
        )
        .await
        .unwrap());
    let bf_activated = store
        .activate_binding(&db, cp.clone(), saved_null.clone(), bf_fp.clone(), now)
        .await
        .unwrap();
    assert!(bf_activated.is_some());
    assert!(store
        .backfill_binding_address_id(&db, 111, "sub-backfill", "addr-backfilled-1")
        .await
        .unwrap());
    let after_backfill = store
        .get_bindings(&db, 111)
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.legacy_subscription_id == "sub-backfill")
        .unwrap();
    assert_eq!(after_backfill.address_id.as_deref(), Some("addr-backfilled-1"));
    assert_eq!(after_backfill.mapping_generation, saved_null.mapping_generation);
    let bf_cutovers: Vec<_> = store
        .get_binding_cutovers(&db, api, 111)
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.binding.legacy_subscription_id == "sub-backfill")
        .collect();
    assert_eq!(bf_cutovers.len(), 1);
    assert_eq!(
        bf_cutovers[0].binding.address_id.as_deref(),
        Some("addr-backfilled-1")
    );
    assert!(bf_cutovers[0].activated_at_utc.is_some());
    // Changing a non-null address_id to a different value MUST still invalidate cutovers!
    null_addr_binding.address_id = Some("addr-different-2".to_owned());
    store.put_binding(&db, null_addr_binding).await.unwrap();
    assert!(!store
        .get_binding_cutovers(&db, api, 111)
        .await
        .unwrap()
        .iter()
        .any(|c| c.binding.legacy_subscription_id == "sub-backfill"));

    // Trigger check: rebinding building MUST rotate mapping_generation and delete cutover row!
    let mut rebound = saved_binding.clone();
    rebound.building = "2".to_owned();
    store.put_binding(&db, rebound).await.unwrap();
    let updated_binding = store.get_bindings(&db, 111).await.unwrap().pop().unwrap();
    assert_ne!(
        updated_binding.mapping_generation,
        saved_binding.mapping_generation
    );
    assert!(store
        .get_binding_cutovers(&db, api, 111)
        .await
        .unwrap()
        .is_empty());

    // Status outbox ordering & error classification sanitization
    assert_eq!(
        store
            .enqueue_status(
                &db,
                BotDataApiTelegramTransition {
                    bot_id: 111,
                    telegram_user_id: 101,
                    blocked: true,
                    occurred_at_utc: now,
                },
            )
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .enqueue_status(
                &db,
                BotDataApiTelegramTransition {
                    bot_id: 111,
                    telegram_user_id: 101,
                    blocked: false,
                    occurred_at_utc: now + Duration::seconds(1),
                },
            )
            .await
            .unwrap(),
        2
    );
    let c1 = store
        .try_claim_next_status(&db, 111, now, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c1.generation, 1);
    assert!(store
        .retry_status(
            &db,
            c1,
            now + Duration::minutes(1),
            "https://secret.example/leak"
        )
        .await
        .unwrap());
    // Generation 2 MUST NOT overtake generation 1 while gen 1 is in backoff!
    assert!(store
        .try_claim_next_status(&db, 111, now + Duration::seconds(2), None)
        .await
        .unwrap()
        .is_none());
    let c1_retry = store
        .try_claim_next_status(&db, 111, now + Duration::minutes(1), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c1_retry.attempts, 1);
    assert!(store
        .complete_status(&db, c1_retry, Some(now))
        .await
        .unwrap());
    let c2 = store
        .try_claim_next_status(&db, 111, now + Duration::minutes(1), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c2.generation, 2);

    // Change feed + atomic address -> address-graph handoff
    store.initialize_change_feed(&db).await.unwrap();
    let page = DataApiChangePage {
        cursor: DataApiChangeCursor {
            epoch: 1,
            regional: 10,
            address: 20,
        },
        reset: false,
        regions: vec![DataApiChangeHint {
            target: "dtek-kyiv".to_owned(),
            version: 10,
            observed_at: None,
        }],
        addresses: vec![DataApiChangeHint {
            target: "addr-1".to_owned(),
            version: 20,
            observed_at: None,
        }],
    };
    assert!(store
        .save_change_page(&db, "SCOPE", None, page)
        .await
        .unwrap());
    let addr_job = store
        .claim_change(&db, "SCOPE", "address", now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(addr_job.target, "addr-1");
    store
        .finish_change(&db, "SCOPE", "address", addr_job, None)
        .await
        .unwrap();
    let graph_job = store
        .claim_change(&db, "SCOPE", "address-graph", now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(graph_job.target, "addr-1");
    assert_eq!(graph_job.version, 20);

    // Reference notices 24h grace period
    store
        .observe_reference_schedule(
            &db,
            ObserveReferenceScheduleRequest {
                api_base_url: api.to_owned(),
                binding: updated_binding.clone(),
                reference_group: Some("GPV1.1".to_owned()),
                now_utc: now,
                cooldown: Duration::days(3),
                selected_line_id: None,
                previous_line_count: 0,
                line_selection_needs_confirmation: false,
                selected_line_missing: false,
            },
        )
        .await
        .unwrap();
    assert!(store
        .claim_reference_schedule_notice(&db, api, 111, now + Duration::hours(12))
        .await
        .unwrap()
        .is_none());
    let notice_claim = store
        .claim_reference_schedule_notice(&db, api, 111, now + Duration::days(1))
        .await
        .unwrap()
        .unwrap();
    assert!(store
        .is_reference_schedule_notice_current(&db, &notice_claim)
        .await
        .unwrap());
    assert!(store
        .complete_reference_schedule_notice(&db, notice_claim, now + Duration::days(1), true)
        .await
        .unwrap());

    // Operator approvals & regional activations
    let mut approvals = HashMap::new();
    approvals.insert("sub-1".to_owned(), fp.clone());
    store
        .save_operator_approvals(&db, api, 111, approvals)
        .await
        .unwrap();
    assert_eq!(
        store.get_operator_approvals(&db, api, 111).await.unwrap()["sub-1"],
        fp
    );
    let mut acts = HashMap::new();
    acts.insert(
        "sub-reg".to_owned(),
        (fp.clone(), "regional_parity".to_owned()),
    );
    store
        .save_regional_activations(&db, api, 111, acts, now)
        .await
        .unwrap();
    assert_eq!(
        store.get_regional_activations(&db, api, 111).await.unwrap()["sub-reg"],
        fp
    );
}

#[tokio::test]
async fn resolved_schedules_compact_dta1_retention_and_safety_guards() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("audit.db");
    let cutoff = ts(2026, 11, 7, 12, 0, 0);
    let sched = format!(" {{\"daySchedules\":[\"{}\"]}} \n", "Ї".repeat(600));
    let lookup = format!("{{\"data\":{{\"1\":\"{}\"}}}}", "x".repeat(400));

    let store = ResolvedAddressScheduleSqliteStore::new(true, true);
    let mk_entry = |captured: DateTime<Utc>, sub: &str, street: &str, group: &str, s: &str| {
        ResolvedAddressScheduleEntry {
            entry_id: 0,
            captured_at_utc: captured,
            region_id: "kyiv".to_owned(),
            subscription_key: sub.to_owned(),
            city: String::new(),
            street: street.to_owned(),
            house: "1".to_owned(),
            resolved_house_key: None,
            group_key: group.to_owned(),
            schedule_json: s.to_owned(),
            address_lookup_json: Some(lookup.clone()),
            outage_info: Some("Preserve".to_owned()),
            ..ResolvedAddressScheduleEntry::default()
        }
    };

    // Seed with exact Python/C# DTA1 vector and verify hash sharing
    let _ = store.load_recent(&db, 1, None).await.unwrap();
    {
        let conn = open_rw_create(&db, 5_000, true).unwrap();
        let frame = STANDARD
            .decode(
                "RFRBMcgEAAAuAAAAeAFTqFZKSawMTs5ITSnNSS1WsopWutA+CkdDYDQERkNgaISAUmytAhcA3owrsA==",
            )
            .unwrap();
        let hash = sha256_hex_lower(sched.as_bytes());
        conn.execute(
            "INSERT INTO resolved_address_schedule_payloads VALUES(?1,?2,?3);",
            params![hash, frame, sched.len() as i64],
        )
        .unwrap();
    }

    // Add rows matching ResolvedScheduleRetentionTests
    let obsolete = format!("{{\"obsolete\":\"{}\"}}", "z".repeat(400));
    store
        .append(
            &db,
            mk_entry(
                cutoff - Duration::days(30),
                "sub",
                "Street",
                "1.1",
                &obsolete,
            ),
        )
        .await
        .unwrap(); // 1 expired dup
    store
        .append(
            &db,
            mk_entry(
                cutoff - Duration::nanoseconds(100),
                "sub",
                "Street",
                "1.1",
                &sched,
            ),
        )
        .await
        .unwrap(); // 2 baseline (cutoff - 1 tick)
    store
        .append(&db, mk_entry(cutoff, "sub", "Street", "1.1", &sched))
        .await
        .unwrap(); // 3 inclusive edge
    store
        .append(
            &db,
            mk_entry(cutoff + Duration::days(1), "sub", "Street", "1.1", &sched),
        )
        .await
        .unwrap(); // 4 recent
    store
        .append(
            &db,
            mk_entry(
                cutoff - Duration::days(10),
                "inactive",
                "Street",
                "1.1",
                &sched,
            ),
        )
        .await
        .unwrap(); // 5 latest for inactive
    store
        .append(&db, mk_entry(cutoff, "sub", "Street", "1.1", &sched))
        .await
        .unwrap(); // 6 unreadable -> kept
    {
        let conn = open_rw_create(&db, 5_000, true).unwrap();
        conn.execute(
            "UPDATE resolved_address_schedules SET captured_at_utc='unknown' WHERE entry_id=6;",
            [],
        )
        .unwrap();
    }
    store
        .append(
            &db,
            mk_entry(cutoff - Duration::days(10), "sub", "other", "1.1", &sched),
        )
        .await
        .unwrap(); // 7 expired other street
    store
        .append(
            &db,
            mk_entry(cutoff - Duration::days(2), "sub", "other", "1.1", &sched),
        )
        .await
        .unwrap(); // 8 closest baseline other street
    store
        .append(
            &db,
            mk_entry(cutoff - Duration::days(40), "sub", "Street", "1.1", &sched),
        )
        .await
        .unwrap(); // 9 latest ID fallback!

    // Add optional maintenance payload indexes (IF NOT EXISTS since fresh DBs now create them automatically)
    {
        let conn = open_rw_create(&db, 5_000, true).unwrap();
        conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS {} ON resolved_address_schedules(schedule_payload_hash) WHERE schedule_payload_hash IS NOT NULL;
             CREATE INDEX IF NOT EXISTS {} ON resolved_address_schedules(address_lookup_payload_hash) WHERE address_lookup_payload_hash IS NOT NULL;",
            ResolvedAddressScheduleSqliteStore::SCHEDULE_PAYLOAD_RETENTION_INDEX,
            ResolvedAddressScheduleSqliteStore::LOOKUP_PAYLOAD_RETENTION_INDEX,
        ))
        .unwrap();
    }

    // Tiny time budget defers atomically without deleting
    let tiny = store
        .prune_history_batch(
            &db,
            RetentionBatchOptions {
                cutoff_utc: cutoff,
                after_entry_id: 0,
                after_payload_hash: None,
                batch_size: 500,
                maximum_duration: StdDuration::from_nanos(1),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(tiny.deferred);
    assert!(tiny.budget_exceeded);
    assert_eq!(tiny.deleted, 0);

    // Full batched retention (batch_size=2)
    let mut after_id = 0i64;
    let mut after_payload = None;
    for _ in 0..50 {
        let batch = store
            .prune_history_batch(
                &db,
                RetentionBatchOptions {
                    cutoff_utc: cutoff,
                    after_entry_id: after_id,
                    after_payload_hash: after_payload,
                    batch_size: 2,
                    maximum_duration: StdDuration::from_secs(2),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!batch.deferred);
        after_id = batch.next_entry_id;
        after_payload = batch.next_payload_hash;
        if batch.reached_end && after_payload.is_none() {
            break;
        }
    }

    // Verify exact surviving IDs (1 & 7 deleted, 2/3/4/5/6/8/9 kept!) and obsolete payload collected
    {
        let conn = open_rw_create(&db, 5_000, true).unwrap();
        let mut stmt = conn
            .prepare("SELECT entry_id FROM resolved_address_schedules ORDER BY entry_id;")
            .unwrap();
        let ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, vec![2, 3, 4, 5, 6, 8, 9]);
        let payload_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM resolved_address_schedule_payloads;",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(payload_count, 2); // sched + lookup only; obsolete deleted!
    }

    // Verify WebApp read store decodes compressed DTA1 frames & boundary baselines
    let web_reader = ResolvedAddressScheduleReadStore::new();
    let baselines = web_reader
        .load_boundary_baselines(&db, "sub", cutoff, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(baselines.len(), 2); // "Street" (id 2) and "other" (id 8)
    assert!(baselines.iter().all(|b| b.schedule_json == sched));

    // Verify cancellation interrupts cleanly
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        store
            .load_replay_address_catalog(&db, cancelled.clone())
            .await,
        Err(StorageError::Cancelled)
    ));
    assert!(matches!(
        store
            .prune_history_batch(&db, RetentionBatchOptions::with_cutoff(cutoff), cancelled)
            .await,
        Err(StorageError::Cancelled)
    ));

    // Verify non-UTC offsets compare by instant, NOT lexical string order!
    let offset_db = tmp.path().join("offsets.db");
    let plus14 = FixedOffset::east_opt(14 * 3600).unwrap();
    let plus3 = FixedOffset::east_opt(3 * 3600).unwrap();
    let minus5 = FixedOffset::west_opt(5 * 3600).unwrap();
    store
        .append_with_offset(
            &offset_db,
            mk_entry(cutoff - Duration::hours(2), "sub", "Street", "1.1", "{}"),
            (cutoff - Duration::hours(2)).with_timezone(&plus14),
        )
        .await
        .unwrap(); // 1: lexically > cutoff, actually older
    store
        .append(
            &offset_db,
            mk_entry(cutoff - Duration::hours(1), "sub", "Street", "1.1", "{}"),
        )
        .await
        .unwrap(); // 2
    store
        .append_with_offset(
            &offset_db,
            mk_entry(cutoff - Duration::hours(1), "sub", "Street", "1.1", "{}"),
            (cutoff - Duration::hours(1)).with_timezone(&plus3),
        )
        .await
        .unwrap(); // 3: tie instant with 2, larger ID wins!
    store
        .append_with_offset(
            &offset_db,
            mk_entry(cutoff, "sub", "Street", "1.1", "{}"),
            cutoff.with_timezone(&minus5),
        )
        .await
        .unwrap(); // 4: lexically < cutoff, actually == cutoff -> kept!
    let _ = store
        .prune_history_batch(
            &offset_db,
            RetentionBatchOptions::with_cutoff(cutoff),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    {
        let conn = open_rw_create(&offset_db, 5_000, true).unwrap();
        let mut stmt = conn
            .prepare("SELECT entry_id FROM resolved_address_schedules ORDER BY entry_id;")
            .unwrap();
        let ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, vec![3, 4]);
    }

    // Retention refuses bot state.db!
    let state_db = tmp.path().join("state.db");
    BotStateSqliteStore::new()
        .save_state(&state_db, &sample_state(), None)
        .await
        .unwrap();
    assert!(matches!(
        store
            .prune_history_batch(
                &state_db,
                RetentionBatchOptions::with_cutoff(cutoff),
                CancellationToken::new()
            )
            .await,
        Err(StorageError::InvalidState(_))
    ));

    // Retention refuses unknown FK dependency and unexpected delete triggers!
    let fk_db = tmp.path().join("fk_guard.db");
    store
        .append(
            &fk_db,
            mk_entry(cutoff - Duration::days(2), "sub", "Street", "1.1", "{}"),
        )
        .await
        .unwrap();
    {
        let conn = open_rw_create(&fk_db, 5_000, true).unwrap();
        conn.execute_batch(
            "CREATE TABLE extra_ref(id INTEGER PRIMARY KEY, entry_id INTEGER REFERENCES resolved_address_schedules(entry_id));",
        )
        .unwrap();
    }
    assert!(matches!(
        store
            .prune_history_batch(
                &fk_db,
                RetentionBatchOptions::with_cutoff(cutoff),
                CancellationToken::new()
            )
            .await,
        Err(StorageError::InvalidState(_))
    ));

    let trig_db = tmp.path().join("trig_guard.db");
    store
        .append(
            &trig_db,
            mk_entry(cutoff - Duration::days(2), "sub", "Street", "1.1", "{}"),
        )
        .await
        .unwrap();
    {
        let conn = open_rw_create(&trig_db, 5_000, true).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER unexpected_del AFTER DELETE ON resolved_address_schedules BEGIN SELECT 1; END;",
        )
        .unwrap();
    }
    assert!(matches!(
        store
            .prune_history_batch(
                &trig_db,
                RetentionBatchOptions::with_cutoff(cutoff),
                CancellationToken::new()
            )
            .await,
        Err(StorageError::InvalidState(_))
    ));

    // Legacy read-only schema (no resolved_address_schedule_payloads table, no resolved_house_key column)
    // opens cleanly via ResolvedAddressScheduleReadStore without modifying DB file bytes.
    let legacy_db = tmp.path().join("legacy_audit.db");
    {
        let conn = open_rw_create(&legacy_db, 5_000, false).unwrap();
        conn.execute_batch(
            "CREATE TABLE resolved_address_schedules (
                 entry_id INTEGER PRIMARY KEY AUTOINCREMENT,
                 captured_at_utc TEXT NOT NULL,
                 region_id TEXT NOT NULL,
                 subscription_key TEXT NOT NULL,
                 city TEXT NOT NULL,
                 street TEXT NOT NULL,
                 house TEXT NOT NULL,
                 group_key TEXT NOT NULL,
                 schedule_json TEXT NOT NULL,
                 address_lookup_json TEXT NULL,
                 publication_id TEXT NULL,
                 publication_updated_at_utc TEXT NULL
             );
             INSERT INTO resolved_address_schedules(
                 captured_at_utc, region_id, subscription_key, city, street, house, group_key, schedule_json
             ) VALUES (
                 '2026-11-01T10:00:00.0000000+00:00', 'kyiv', 'legacy-sub', 'Київ', 'Хрещатик', '1', '1.1', '{\"legacy\":true}'
             );",
        )
        .unwrap();
    }
    let before_bytes = std::fs::read(&legacy_db).unwrap();
    let legacy_latest = web_reader
        .load_latest_by_subscription(&legacy_db, "legacy-sub")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy_latest.schedule_json, "{\"legacy\":true}");
    assert_eq!(legacy_latest.house, "1");
    let after_bytes = std::fs::read(&legacy_db).unwrap();
    assert_eq!(before_bytes, after_bytes);
}

#[tokio::test]
async fn house_outage_reminders_metrics_and_assistant_context() {
    let tmp = TempDir::new().unwrap();
    let state_db = tmp.path().join("state.db");
    let now = ts(2026, 11, 7, 12, 0, 0);

    // Seed parent subscriptions for FK checks
    let mut state = sample_state();
    let mut sub2 = state.subscriptions["sub-1"].clone();
    sub2.subscription_id = "sub-2".to_owned();
    state.subscriptions.insert("sub-2".to_owned(), sub2);
    BotStateSqliteStore::new()
        .save_state(&state_db, &state, None)
        .await
        .unwrap();

    // 1. HouseOutageNotificationStore (dedup across sibling lines + uncertainty guard)
    let house_store = HouseOutageNotificationStore::new();
    let outage = HouseOutageObservation {
        reported: true,
        kind: "emergency".to_owned(),
        reason: "Аварійні роботи".to_owned(),
        sub_type: "Екстрені".to_owned(),
        start_text: "10:00".to_owned(),
        end_text: "14:00".to_owned(),
    };
    let c1 = house_store
        .observe_and_claim(
            &state_db,
            HouseOutageObserveRequest {
                publication_id: "sub-1".to_owned(),
                target: "TARGET".to_owned(),
                observation: Some(outage.clone()),
                enabled: true,
                now,
                emergency_only: true,
                notify_restoration_time_changes: true,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        house_store
            .reserve_target(&state_db, c1.clone(), now)
            .await
            .unwrap()
            .status,
        HouseOutageTargetReservation::Reserved
    );
    let c2 = house_store
        .observe_and_claim(
            &state_db,
            HouseOutageObserveRequest {
                publication_id: "sub-2".to_owned(),
                target: "TARGET".to_owned(),
                observation: Some(outage),
                enabled: true,
                now,
                emergency_only: true,
                notify_restoration_time_changes: true,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        house_store
            .reserve_target(&state_db, c2.clone(), now)
            .await
            .unwrap()
            .status,
        HouseOutageTargetReservation::InFlight
    );
    assert!(house_store.acknowledge(&state_db, c1).await.unwrap());
    assert_eq!(
        house_store
            .reserve_target(&state_db, c2.clone(), now)
            .await
            .unwrap()
            .status,
        HouseOutageTargetReservation::AlreadySent
    );
    assert!(house_store
        .acknowledge_sibling_delivery(&state_db, c2)
        .await
        .unwrap());

    // 2. ScheduleReminderStore
    let rem_store = ScheduleReminderStore::new();
    let occ = ScheduleReminderOccurrence {
        group: "GPV1.1".to_owned(),
        start_utc: now + Duration::minutes(15),
        end_utc: now + Duration::minutes(105),
        minutes: 15,
    };
    let rclaim = rem_store
        .observe_and_claim(&state_db, "sub-1", "tgt", vec![occ.clone()], now)
        .await
        .unwrap()
        .unwrap();
    assert!(rem_store.acknowledge(&state_db, rclaim).await.unwrap());
    assert!(rem_store
        .observe_and_claim(
            &state_db,
            "sub-1",
            "tgt",
            vec![occ],
            now + Duration::seconds(30)
        )
        .await
        .unwrap()
        .is_none());

    // 3. ScheduleDeliveryMetricsStore (100/source retention + atomic rollback + diagnostics)
    let metrics = ScheduleDeliveryMetricsStore::new();
    let mut days = BTreeMap::new();
    days.insert(1, "seed".to_owned());
    assert!(metrics
        .observe(
            &state_db,
            ObserveDeliveryRequest {
                source_key: "dtek-kyiv".to_owned(),
                source_name: "ДТЕК Київ".to_owned(),
                days: days.clone(),
                slots: "s".to_owned(),
                source_updated_at_utc: Some(now),
                subscription_ids: vec!["sub-1".to_owned(), "sub-2".to_owned()],
                detected_at_utc: now,
                publication_keys: None,
                api_snapshot: None,
            },
        )
        .await
        .unwrap()
        .is_none());

    days.insert(1, "v1".to_owned());
    let mut pkeys = HashMap::new();
    pkeys.insert("sub-1".to_owned(), "pk1".to_owned());
    pkeys.insert("sub-2".to_owned(), "pk2".to_owned());
    let obs = metrics
        .observe(
            &state_db,
            ObserveDeliveryRequest {
                source_key: "dtek-kyiv".to_owned(),
                source_name: "ДТЕК Київ".to_owned(),
                days: days.clone(),
                slots: "s".to_owned(),
                source_updated_at_utc: Some(now + Duration::seconds(1)),
                subscription_ids: vec!["sub-1".to_owned(), "sub-2".to_owned()],
                detected_at_utc: now + Duration::seconds(1),
                publication_keys: Some(pkeys),
                api_snapshot: Some(DataApiSnapshotObservation {
                    snapshot_id: 17,
                    observed_at_utc: Some(now),
                }),
            },
        )
        .await
        .unwrap()
        .unwrap();

    metrics
        .record_attempt(&state_db, Some(&obs), "sub-1", now + Duration::seconds(2))
        .await
        .unwrap();
    metrics
        .record_deferred(
            &state_db,
            Some(&obs),
            RecordDeferredDelivery {
                subscription_id: "sub-2".to_owned(),
                reason: "rate_limited".to_owned(),
                error: Some("429".to_owned()),
                retry_not_before_utc: Some(now + Duration::seconds(10)),
                now_utc: now + Duration::seconds(2),
            },
        )
        .await
        .unwrap();
    metrics
        .record_accepted_async(&state_db, Some(&obs), "sub-1", now + Duration::seconds(3))
        .await
        .unwrap();
    metrics
        .record_recipient(
            &state_db,
            Some(&obs),
            RecordRecipientOutcome {
                subscription_id: "sub-1".to_owned(),
                success: true,
                published: true,
                superseded: false,
                completed_at_utc: now + Duration::seconds(3),
            },
        )
        .await
        .unwrap();

    // Exclude blocked sub-2 -> cohort completes!
    let ex = metrics.capture_blocked_recipients(&[ScheduleDeliveryRecipientKey {
        source_key: "dtek-kyiv".to_owned(),
        subscription_id: "sub-2".to_owned(),
        publication_key: "pk2".to_owned(),
    }]);
    assert_eq!(ex.len(), 1);
    metrics
        .exclude_blocked_recipients(&state_db, &ex, now + Duration::seconds(4))
        .await
        .unwrap();

    let restarted = ScheduleDeliveryMetricsStore::new();
    restarted.initialize(&state_db).await.unwrap();
    let snap = restarted.snapshot();
    assert_eq!(snap.len(), 1);
    assert!(snap[0].is_complete());
    assert_eq!(snap[0].delivered, 1);
    assert_eq!(snap[0].excluded, 1);
    assert_eq!(snap[0].first_delivery_milliseconds, Some(2000.0));
    assert_eq!(snap[0].worst_queue_wait_milliseconds, Some(1000.0));

    // Verify fast read-only queries match full initialize() snapshot & recipients.
    let fast_metrics = ScheduleDeliveryMetricsStore::load_recent_metrics_from_disk(&state_db, 10)
        .await
        .unwrap();
    assert_eq!(fast_metrics.len(), 1);
    assert_eq!(fast_metrics[0].update_id, snap[0].update_id);
    assert_eq!(fast_metrics[0].delivered, snap[0].delivered);
    assert_eq!(fast_metrics[0].excluded, snap[0].excluded);
    assert_eq!(
        fast_metrics[0].worst_queue_wait_milliseconds,
        snap[0].worst_queue_wait_milliseconds
    );
    let fast_recipients = ScheduleDeliveryMetricsStore::load_recipients_from_disk(
        &state_db,
        &snap[0].update_id,
    )
    .await
    .unwrap();
    let full_recipients = restarted.recipient_snapshot(&snap[0].update_id);
    assert_eq!(fast_recipients.len(), full_recipients.len());
    assert_eq!(fast_recipients.len(), 2);

    let missing_db = tmp.path().join("does-not-exist.db");
    assert!(
        ScheduleDeliveryMetricsStore::load_recent_metrics_from_disk(&missing_db, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        ScheduleDeliveryMetricsStore::load_recipients_from_disk(&missing_db, &snap[0].update_id)
            .await
            .unwrap()
            .is_empty()
    );

    // Verify 100 updates retained per source (and cascades recipients)
    for version in 2..=105 {
        days.insert(1, format!("v{version}"));
        let _ = metrics
            .observe(
                &state_db,
                ObserveDeliveryRequest {
                    source_key: "dtek-kyiv".to_owned(),
                    source_name: "ДТЕК Київ".to_owned(),
                    days: days.clone(),
                    slots: "s".to_owned(),
                    source_updated_at_utc: Some(now + Duration::seconds(version)),
                    subscription_ids: vec!["sub-1".to_owned()],
                    detected_at_utc: now + Duration::seconds(version),
                    publication_keys: None,
                    api_snapshot: None,
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(metrics.snapshot().len(), 100);

    // Verify atomic in-memory rollback when SQLite persistence fails (e.g., failing trigger)
    {
        let conn = open_rw_create(&state_db, 5_000, true).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_metrics_insert BEFORE INSERT ON schedule_delivery_updates
             BEGIN SELECT RAISE(ABORT, 'simulated disk error'); END;",
        )
        .unwrap();
    }
    let snapshot_before_fail = metrics.snapshot();
    days.insert(1, "v_fail".to_owned());
    let fail_res = metrics
        .observe(
            &state_db,
            ObserveDeliveryRequest {
                source_key: "dtek-kyiv".to_owned(),
                source_name: "ДТЕК Київ".to_owned(),
                days: days.clone(),
                slots: "s".to_owned(),
                source_updated_at_utc: Some(now + Duration::seconds(200)),
                subscription_ids: vec!["sub-1".to_owned()],
                detected_at_utc: now + Duration::seconds(200),
                publication_keys: None,
                api_snapshot: None,
            },
        )
        .await;
    assert!(fail_res.is_err());
    assert_eq!(metrics.snapshot().len(), snapshot_before_fail.len());
    assert_eq!(
        metrics.snapshot().first().map(|m| &m.update_id),
        snapshot_before_fail.first().map(|m| &m.update_id)
    );
    {
        let conn = open_rw_create(&state_db, 5_000, true).unwrap();
        conn.execute_batch("DROP TRIGGER fail_metrics_insert;")
            .unwrap();
    }

    // Verify busy writer defers retention cleanly (3 rows so row 1 is deletable while row 2 is pre-cutoff baseline)
    let busy_db = tmp.path().join("busy.db");
    let rs = ResolvedAddressScheduleSqliteStore::new(false, false);
    for captured_at in [now - Duration::days(20), now - Duration::days(10), now] {
        rs.append(
            &busy_db,
            ResolvedAddressScheduleEntry {
                captured_at_utc: captured_at,
                region_id: "kyiv".to_owned(),
                subscription_key: "s".to_owned(),
                street: "st".to_owned(),
                house: "1".to_owned(),
                group_key: "1.1".to_owned(),
                schedule_json: "{}".to_owned(),
                ..ResolvedAddressScheduleEntry::default()
            },
        )
        .await
        .unwrap();
    }
    {
        let mut locker = open_rw_create(&busy_db, 5_000, true).unwrap();
        let tx = locker
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let deferred = rs
            .prune_history_batch(
                &busy_db,
                RetentionBatchOptions::with_cutoff(now - Duration::days(7)),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(deferred.deferred);
        assert_eq!(deferred.deleted, 0);
        tx.rollback().unwrap();
    }

    // 4. AssistantConversationContextStore (24h TTL, scope, control-char rejection, delete)
    let ctx_db = AssistantConversationContextStore::path_for(tmp.path(), 24, 6).unwrap();
    let stored = AssistantStoredContext {
        scope: "SCOPE1".to_owned(),
        updated_at: now,
        address: Some(AssistantAddressCandidate {
            source_id: "dtek-kyiv".to_owned(),
            settlement: String::new(),
            street: "вул. Тестова".to_owned(),
            building: "1".to_owned(),
        }),
        owned_subscription_id: Some(473),
        group: Some(AssistantGroupCandidate {
            source_id: "dtek-kyiv".to_owned(),
            group: "GPV1.1".to_owned(),
        }),
        source_id: Some("dtek-kyiv".to_owned()),
        source_label: Some("ДТЕК Київ".to_owned()),
        requested_date: NaiveDate::from_ymd_opt(2026, 11, 8),
        schedule_intent: true,
        power_status_intent: true,
        power_focus: Some("next".to_owned()),
        pending_group: None,
        pending_address_query: None,
    };
    AssistantConversationContextStore::save(&ctx_db, 123, stored.clone(), Duration::hours(24))
        .await
        .unwrap();
    assert_eq!(
        AssistantConversationContextStore::load(&ctx_db, 123, "SCOPE1", now + Duration::hours(1))
            .await
            .unwrap(),
        Some(stored.clone())
    );
    // A reset does not reach historical backups. Rehearse restoring one on
    // another path, without ever opening a real user database.
    let backup = tmp.path().join("before-reset.sqlite");
    rusqlite::Connection::open(&ctx_db)
        .unwrap()
        .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();
    // Wrong scope / expired / reset returns None
    assert!(
        AssistantConversationContextStore::load(&ctx_db, 123, "OTHER", now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(AssistantConversationContextStore::load(
        &ctx_db,
        123,
        "SCOPE1",
        now + Duration::hours(25)
    )
    .await
    .unwrap()
    .is_none());
    AssistantConversationContextStore::delete(&ctx_db, 123)
        .await
        .unwrap();
    assert!(
        AssistantConversationContextStore::load(&ctx_db, 123, "SCOPE1", now)
            .await
            .unwrap()
            .is_none()
    );
    let restored = tmp.path().join("restored-context.sqlite");
    std::fs::copy(&backup, &restored).unwrap();
    assert_eq!(
        AssistantConversationContextStore::load(&restored, 123, "SCOPE1", now)
            .await
            .unwrap(),
        Some(stored)
    );
    // Reapply the reset on the isolated restore before using its contents.
    AssistantConversationContextStore::delete(&restored, 123)
        .await
        .unwrap();
    assert!(
        AssistantConversationContextStore::load(&restored, 123, "SCOPE1", now)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn contract_a_save_publication_day_bom_nullable_ts_fresh_pruning_and_offset_filter() {
    let tmp = TempDir::new().unwrap();

    // 1. Contract A: 4-arg save_publication_day writes single day row without overwriting subscription row,
    //    rejects missing subscription, and keeps incremental diff tracking coherent on rollback!
    let state_db = tmp.path().join("contract-a-state.db");
    let bot_store = BotStateSqliteStore::new();
    let state = sample_state();
    bot_store.save_state(&state_db, &state, None).await.unwrap();

    let missing_err = bot_store
        .save_publication_day(&state_db, "missing-sub", "2026-10-18", &DayMessageState::default())
        .await
        .unwrap_err();
    assert!(matches!(missing_err, StorageError::InvalidState(_)));

    let pending_day = DayMessageState {
        day_epoch: 1_792_281_600,
        message_id: 0,
        pending_publish_operation_key: Some("schedule:sub-1:2026-10-18".to_owned()),
        pending_publish_registered_at_utc: Some(ts(2026, 10, 16, 10, 5, 0)),
        updated_at_utc: ts(2026, 10, 16, 10, 5, 0),
        ..DayMessageState::default()
    };
    bot_store
        .save_publication_day(&state_db, "sub-1", "2026-10-18", &pending_day)
        .await
        .unwrap();

    // Simulate failed publish rollback: `state` in memory never committed "2026-10-18", then `save_state` runs.
    bot_store.save_state(&state_db, &state, None).await.unwrap();
    let reloaded = bot_store
        .try_load_state(&state_db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !reloaded.subscriptions["sub-1"]
            .day_messages
            .contains_key("2026-10-18"),
        "rolled-back pending day must be deleted by next incremental save_state"
    );

    // 2. UTF-8 BOM in legacy JSON file + empty nullable timestamps + unknown setup list_type
    let bom_json_path = tmp.path().join("legacy-bom.json");
    std::fs::write(
        &bom_json_path,
        "\u{feff}{\"lastUpdateId\": 42, \"telegramPollingStreamVersion\": 1, \"subscriptions\": {}}",
    )
    .unwrap();
    let from_bom = BotStateSqliteStore::try_load_legacy_json_file(&bom_json_path)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from_bom.last_update_id, 42);

    {
        let conn = open_rw_create(&state_db, 5_000, true).unwrap();
        conn.execute(
            "UPDATE user_preferences SET telegram_blocked_at_utc = '' WHERE user_key = '101';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE subscriptions SET reminder_configured_at_utc = '', assistant_first_delivery_at_utc = '' WHERE subscription_id = 'sub-1';",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE subscription_day_messages SET pending_publish_registered_at_utc = '' WHERE subscription_id = 'sub-1';",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO setup_session_list_items(session_key, list_type, item_index, item_value) VALUES('101:101', 999, 0, 'ghost-item');",
            [],
        )
        .unwrap();
    }
    let cleaned = bot_store
        .try_load_state(&state_db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleaned.user_preferences["101"].telegram_blocked_at_utc, None);
    assert_eq!(
        cleaned.subscriptions["sub-1"].reminder_configured_at_utc,
        None
    );
    assert_eq!(
        cleaned.subscriptions["sub-1"].assistant_first_delivery_at_utc,
        None
    );
    for dm in cleaned.subscriptions["sub-1"].day_messages.values() {
        assert_eq!(dm.pending_publish_registered_at_utc, None);
    }
    assert!(
        !cleaned.setup_sessions["101:101"]
            .city_candidates
            .iter()
            .any(|v| v == "ghost-item")
    );

    // 3. Fresh DB creates payload retention indexes automatically AND sets reached_end=false when payload cursor remains!
    let fresh_audit_db = tmp.path().join("fresh-audit.db");
    let audit_store = ResolvedAddressScheduleSqliteStore::new(true, true);
    let cutoff = ts(2026, 10, 20, 0, 0, 0);
    let orphan_payload_1 = format!("{{\"orphan\":1,\"pad\":\"{}\"}}", "x".repeat(400));
    let orphan_payload_2 = format!("{{\"orphan\":2,\"pad\":\"{}\"}}", "y".repeat(400));
    let kept_payload = format!("{{\"kept\":true,\"pad\":\"{}\"}}", "z".repeat(400));

    for (idx, payload) in [
        (30i64, &orphan_payload_1),
        (25i64, &orphan_payload_2),
        (10i64, &kept_payload),
    ] {
        audit_store
            .append(
                &fresh_audit_db,
                ResolvedAddressScheduleEntry {
                    entry_id: 0,
                    captured_at_utc: cutoff - Duration::days(idx),
                    region_id: "kyiv".to_owned(),
                    subscription_key: "sub-fresh".to_owned(),
                    city: "Київ".to_owned(),
                    street: "вул. Нова".to_owned(),
                    house: "1".to_owned(),
                    group_key: "1.1".to_owned(),
                    schedule_json: payload.clone(),
                    resolved_house_key: None,
                    address_lookup_json: None,
                    outage_info: None,
                    outage_sub_type: None,
                    outage_start_date: None,
                    outage_end_date: None,
                    outage_update_timestamp: None,
                },
            )
            .await
            .unwrap();
    }

    // With batch_size = 2: 3 candidate entries -> batch 1 scans 2 entries and 2 payloads (next_payload_hash.is_some()).
    let b1 = audit_store
        .prune_history_batch(
            &fresh_audit_db,
            RetentionBatchOptions {
                cutoff_utc: cutoff,
                after_entry_id: 0,
                after_payload_hash: None,
                batch_size: 2,
                maximum_duration: StdDuration::from_secs(5),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!b1.reached_end);
    assert!(b1.next_payload_hash.is_some());

    // Batch 2 scans only 1 remaining entry (< batch_size=2), OR suppose entries are already done (after_entry_id=999)
    // while 3 payloads exist and batch_size=2 -> entries_done is true, next_payload_hash is Some -> reached_end MUST be false!
    let payload_only_batch = audit_store
        .prune_history_batch(
            &fresh_audit_db,
            RetentionBatchOptions {
                cutoff_utc: cutoff,
                after_entry_id: 999,
                after_payload_hash: None,
                batch_size: 1,
                maximum_duration: StdDuration::from_secs(5),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(payload_only_batch.next_payload_hash.is_some());
    assert!(
        !payload_only_batch.reached_end,
        "reached_end must remain false while next_payload_hash is Some"
    );

    // Finish pruning all orphan payloads on the fresh DB without any manual CREATE INDEX!
    let final_batch = audit_store
        .prune_history_batch(
            &fresh_audit_db,
            RetentionBatchOptions {
                cutoff_utc: cutoff,
                after_entry_id: 0,
                after_payload_hash: None,
                batch_size: 50,
                maximum_duration: StdDuration::from_secs(5),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(final_batch.reached_end);
    {
        let conn = open_rw_create(&fresh_audit_db, 5_000, true).unwrap();
        let remaining_payloads: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM resolved_address_schedule_payloads;",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_payloads, 1, "fresh DB must prune orphan payloads out-of-the-box");
    }

    // 4. Offset-aware captured_from_utc filtering in both write and read stores!
    let offset_db = tmp.path().join("offset-filter.db");
    let east3 = FixedOffset::east_opt(3 * 3600).unwrap();
    let west5 = FixedOffset::west_opt(5 * 3600).unwrap();

    // Entry A: 2026-06-01T23:30:00Z formatted in +03:00 -> "2026-06-02T02:30:00.0000000+03:00" (BEFORE 2026-06-02T00:00:00Z!)
    let instant_before = ts(2026, 6, 1, 23, 30, 0);
    audit_store
        .append_with_offset(
            &offset_db,
            ResolvedAddressScheduleEntry {
                entry_id: 0,
                captured_at_utc: instant_before,
                region_id: "kyiv".to_owned(),
                subscription_key: "sub-off".to_owned(),
                city: "Київ".to_owned(),
                street: "вул. Зміщення".to_owned(),
                house: "1".to_owned(),
                group_key: "1.1".to_owned(),
                schedule_json: "{\"seq\":1}".to_owned(),
                resolved_house_key: None,
                address_lookup_json: None,
                outage_info: None,
                outage_sub_type: None,
                outage_start_date: None,
                outage_end_date: None,
                outage_update_timestamp: None,
            },
            instant_before.with_timezone(&east3),
        )
        .await
        .unwrap();

    // Entry B: 2026-06-02T01:00:00Z formatted in -05:00 -> "2026-06-01T20:00:00.0000000-05:00" (AFTER 2026-06-02T00:00:00Z!)
    let instant_after = ts(2026, 6, 2, 1, 0, 0);
    audit_store
        .append_with_offset(
            &offset_db,
            ResolvedAddressScheduleEntry {
                entry_id: 0,
                captured_at_utc: instant_after,
                region_id: "kyiv".to_owned(),
                subscription_key: "sub-off".to_owned(),
                city: "Київ".to_owned(),
                street: "вул. Зміщення".to_owned(),
                house: "1".to_owned(),
                group_key: "1.1".to_owned(),
                schedule_json: "{\"seq\":2}".to_owned(),
                resolved_house_key: None,
                address_lookup_json: None,
                outage_info: None,
                outage_sub_type: None,
                outage_start_date: None,
                outage_end_date: None,
                outage_update_timestamp: None,
            },
            instant_after.with_timezone(&west5),
        )
        .await
        .unwrap();

    let filter_from = ts(2026, 6, 2, 0, 0, 0);
    let rw_rows = audit_store
        .load_by_subscription(&offset_db, "sub-off", Some(filter_from))
        .await
        .unwrap();
    assert_eq!(rw_rows.len(), 1);
    assert_eq!(rw_rows[0].schedule_json, "{\"seq\":2}");

    let ro_store = ResolvedAddressScheduleReadStore::new();
    let ro_rows = ro_store
        .load_by_subscription(&offset_db, "sub-off", Some(filter_from))
        .await
        .unwrap();
    assert_eq!(ro_rows.len(), 1);
    assert_eq!(ro_rows[0].schedule_json, "{\"seq\":2}");
}
