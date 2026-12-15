use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, Duration, TimeZone, Utc};
use dtek_storage::dotnet_compat::{
    audit_timestamp_ticks, datetime_to_dotnet_utc_ticks, format_dotnet_offset_o,
    format_dotnet_utc_o, push_dotnet_json_string, quota_day_window, resolve_strict_timezone,
    DOTNET_UNIX_EPOCH_TICKS,
};
use dtek_storage::dta1::{EncodedAuditPayload, ResolvedAuditPayload};
use dtek_storage::sqlite::{open_rw_create, register_audit_utc_ticks_udf};
use dtek_storage::{
    InteractiveSyncEnqueueResult, InteractiveSyncJob, InteractiveSyncQueueStore,
    PostAppearanceLaunchRequest, PostAppearanceWebAppLaunchStore, PostSettingsLoadResult,
    PostSettingsStore, ResolvedAddressScheduleReadStore, StorageError, SubmissionLaunchIdentity,
    TelegramWebAppSubmissionEnqueueResult, TelegramWebAppSubmissionStore,
    TelegramWebAppSubscriptionOwnerStore, TemplateAssistantQuotaConfig,
    TemplateAssistantQuotaStore, TemplateAssistantSessionStore, TemplateEditorGrantStore,
};
use std::sync::Arc;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[test]
fn dta1_decodes_exact_csharp_python_vector_and_roundtrips() {
    let expected = format!(" {{\"daySchedules\":[\"{}\"]}} \n", "Ї".repeat(600));
    let b64 = "RFRBMcgEAAAuAAAAeAFTqFZKSawMTs5ITSnNSS1WsopWutA+CkdDYDQERkNgaISAUmytAhcA3owrsA==";
    let frame = STANDARD.decode(b64).unwrap();
    let decoded = ResolvedAuditPayload::decode_frame(&frame).unwrap();
    assert_eq!(decoded, expected);

    // Round-trip our own compressor
    let encoded = ResolvedAuditPayload::compress(&expected).unwrap();
    let EncodedAuditPayload::Blob(our_frame) = encoded else {
        panic!("expected DTA1 blob for compressible >512B payload");
    };
    assert_eq!(&our_frame[0..4], b"DTA1");
    assert!(our_frame.len() < expected.len());
    assert_eq!(
        ResolvedAuditPayload::decode_frame(&our_frame).unwrap(),
        expected
    );

    // Small payload stays TEXT
    let small = "{\"a\":1}";
    assert_eq!(
        ResolvedAuditPayload::compress(small).unwrap(),
        EncodedAuditPayload::Text(small.to_owned())
    );
}

#[test]
fn dta1_rejects_corrupt_and_bomb_frames() {
    assert!(ResolvedAuditPayload::decode_frame(b"short").is_err());
    assert!(ResolvedAuditPayload::decode_frame(b"XXXX00000000").is_err());

    // Declared length < 512 rejected
    let mut bad_len = Vec::new();
    bad_len.extend_from_slice(b"DTA1");
    bad_len.extend_from_slice(&100i32.to_le_bytes());
    bad_len.extend_from_slice(&4i32.to_le_bytes());
    bad_len.extend_from_slice(&[0u8; 4]);
    assert!(ResolvedAuditPayload::decode_frame(&bad_len).is_err());

    // Declared length > 16 MiB rejected
    let mut bomb_len = Vec::new();
    bomb_len.extend_from_slice(b"DTA1");
    bomb_len.extend_from_slice(&(16 * 1024 * 1024 + 1i32).to_le_bytes());
    bomb_len.extend_from_slice(&4i32.to_le_bytes());
    bomb_len.extend_from_slice(&[0u8; 4]);
    assert!(ResolvedAuditPayload::decode_frame(&bomb_len).is_err());

    // Valid compressed frame whose declared orig_len is smaller than actual decompressed payload (decompression bomb)
    let big = "a".repeat(2048);
    let EncodedAuditPayload::Blob(mut frame) = ResolvedAuditPayload::compress(&big).unwrap() else {
        panic!("expected blob");
    };
    // Lie in header claiming orig_len = 1024 instead of 2048
    frame[4..8].copy_from_slice(&1024i32.to_le_bytes());
    assert!(ResolvedAuditPayload::decode_frame(&frame).is_err());
}

#[test]
fn audit_utc_ticks_and_dotnet_json_escaping_match_csharp() {
    let unix_epoch = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap();
    assert_eq!(
        datetime_to_dotnet_utc_ticks(unix_epoch),
        Some(DOTNET_UNIX_EPOCH_TICKS)
    );
    let ts_2026 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    assert_eq!(
        datetime_to_dotnet_utc_ticks(ts_2026),
        Some(639_028_224_000_000_000)
    );
    assert_eq!(
        format_dotnet_offset_o(ts_2026),
        "2026-01-01T00:00:00.0000000+00:00"
    );
    assert_eq!(format_dotnet_utc_o(ts_2026), "2026-01-01T00:00:00.0000000Z");

    // Equal instants with different offsets produce equal ticks
    let z = audit_timestamp_ticks("2026-11-07T11:00:00Z").unwrap();
    let plus3 = audit_timestamp_ticks("2026-11-07T14:00:00+03:00").unwrap();
    let minus5 = audit_timestamp_ticks("2026-11-07T06:00:00-05:00").unwrap();
    assert_eq!(z, plus3);
    assert_eq!(z, minus5);

    // Sub-second 100ns tick precision
    let t0 = audit_timestamp_ticks("2026-11-07T12:00:00.0000000Z").unwrap();
    let t_minus_1 = audit_timestamp_ticks("2026-11-07T11:59:59.9999999+00:00").unwrap();
    assert_eq!(t0 - t_minus_1, 1);

    // Invalid inputs MUST return None
    for bad in [
        "",
        "   ",
        "unknown",
        "2026-11-07 12:00:00Z",
        "2026-11-07t12:00:00Z",
        "2026-11-07T12:00:00z",
        "2026-11-07T12:00:00",
        "2026-11-07T12:00:00+0200",
        "2026-11-07T12:00:00+15:00",
    ] {
        assert_eq!(
            audit_timestamp_ticks(bad),
            None,
            "expected None for {bad:?}"
        );
    }

    // Verify SQLite UDF registration
    let tmp = TempDir::new().unwrap();
    let conn = open_rw_create(&tmp.path().join("udf.db"), 5_000, true).unwrap();
    register_audit_utc_ticks_udf(&conn).unwrap();
    let sql_ticks: Option<i64> = conn
        .query_row("SELECT audit_utc_ticks('2026-01-01T00:00:00Z');", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(sql_ticks, Some(639_028_224_000_000_000));
    let sql_null: Option<i64> = conn
        .query_row("SELECT audit_utc_ticks('unknown');", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sql_null, None);

    // Exact .NET System.Text.Json escaping vector verified against .NET runtime
    let mut escaped = String::new();
    escaped.push('[');
    for (idx, item) in [
        "emergency",
        "Аварійні роботи",
        "a<b&c>d'e+f\"g\\h`i",
        "07:00",
        "12:00",
    ]
    .iter()
    .enumerate()
    {
        if idx > 0 {
            escaped.push(',');
        }
        push_dotnet_json_string(&mut escaped, item);
    }
    escaped.push(']');
    assert_eq!(
        escaped,
        r#"["emergency","\u0410\u0432\u0430\u0440\u0456\u0439\u043D\u0456 \u0440\u043E\u0431\u043E\u0442\u0438","a\u003Cb\u0026c\u003Ed\u0027e\u002Bf\u0022g\\h\u0060i","07:00","12:00"]"#
    );
}

#[test]
fn kyiv_quota_window_handles_dst_and_aliases() {
    for (zone, now, expected_reset) in [
        (
            "Europe/Kyiv",
            "2026-03-28T22:30:00Z",
            "2026-03-29T21:00:00Z",
        ),
        (
            "Europe/Kyiv",
            "2026-10-24T21:30:00Z",
            "2026-10-25T22:00:00Z",
        ),
        (
            "Europe/Kiev",
            "2026-03-28T22:30:00Z",
            "2026-03-29T21:00:00Z",
        ),
        (
            "Europe/Kiev",
            "2026-10-24T21:30:00Z",
            "2026-10-25T22:00:00Z",
        ),
        (
            "FLE Standard Time",
            "2026-03-28T22:30:00Z",
            "2026-03-29T21:00:00Z",
        ),
        (
            "FLE Standard Time",
            "2026-10-24T21:30:00Z",
            "2026-10-25T22:00:00Z",
        ),
    ] {
        let tz = resolve_strict_timezone(zone).unwrap();
        let now_dt: DateTime<Utc> = now.parse().unwrap();
        let expected_dt: DateTime<Utc> = expected_reset.parse().unwrap();
        let (_, reset) = quota_day_window(now_dt, tz).unwrap();
        assert_eq!(reset, expected_dt, "zone={zone} now={now}");
    }

    for invalid in ["Invalid/QuotaTimeZone", "", "   "] {
        assert!(matches!(
            resolve_strict_timezone(invalid),
            Err(StorageError::TimeZoneNotFound(_))
        ));
    }
}

#[tokio::test]
async fn template_editor_grants_enforce_uppercase_hash_ttl_and_cap() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    // Missing DB read-only does not create file
    assert!(
        TemplateEditorGrantStore::find(&db, Some(&"A".repeat(43)), now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!db.exists());

    // Issue 25 grants -> oldest 5 evicted, newest 20 kept
    let mut tokens = Vec::new();
    for i in 0..25 {
        let tok = TemplateEditorGrantStore::issue(&db, 42, "sub-1", now + Duration::seconds(i))
            .await
            .unwrap();
        assert!(TemplateEditorGrantStore::is_well_formed(&tok));
        tokens.push(tok);
    }

    let check_now = now + Duration::seconds(30);
    for old in &tokens[0..5] {
        assert!(TemplateEditorGrantStore::find(&db, Some(old), check_now)
            .await
            .unwrap()
            .is_none());
    }
    let newest = tokens.last().unwrap();
    let grant = TemplateEditorGrantStore::find(&db, Some(newest), check_now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grant.owner_user_id, 42);
    assert_eq!(grant.subscription_id, "sub-1");

    // Lowercase hash MUST be rejected by find_by_hash (C# parity)
    let upper_hash = TemplateEditorGrantStore::hash_token(newest);
    assert!(upper_hash
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)));
    assert!(TemplateEditorGrantStore::find_by_hash(
        &db,
        Some(&upper_hash.to_lowercase()),
        check_now
    )
    .await
    .unwrap()
    .is_none());
    assert!(
        TemplateEditorGrantStore::find_by_hash(&db, Some(&upper_hash), check_now)
            .await
            .unwrap()
            .is_some()
    );

    // Expired after 24h
    assert!(
        TemplateEditorGrantStore::find(&db, Some(newest), now + Duration::hours(25))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn post_appearance_launches_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    let store = PostAppearanceWebAppLaunchStore::new();
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    assert!(!store.has_active(&db, now).await.unwrap());
    assert!(!db.exists());

    let prev = store
        .issue(
            &db,
            PostAppearanceLaunchRequest {
                owner_id: 42,
                subscription_id: "sub-1".to_owned(),
                launch_id: "l1".to_owned(),
                fingerprint: "fp1".to_owned(),
                expires_at: now + Duration::minutes(15),
                message_id: Some(100),
            },
        )
        .await
        .unwrap();
    assert_eq!(prev, None);
    assert!(store.has_active(&db, now).await.unwrap());

    let prev2 = store
        .issue(
            &db,
            PostAppearanceLaunchRequest {
                owner_id: 42,
                subscription_id: "sub-1".to_owned(),
                launch_id: "l2".to_owned(),
                fingerprint: "fp2".to_owned(),
                expires_at: now + Duration::minutes(15),
                message_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(prev2, Some(100));

    store
        .set_message(&db, 42, "sub-1", "l2", 200)
        .await
        .unwrap();
    let read = store.read(&db, 42, "sub-1").await.unwrap().unwrap();
    assert_eq!(read.message_id, Some(200));
    assert!(!read.consumed && !read.canceled);

    let canceled_msgs = store.cancel_owner(&db, 42).await.unwrap();
    assert_eq!(canceled_msgs, vec![200]);
    let after_cancel = store.read(&db, 42, "sub-1").await.unwrap().unwrap();
    assert!(after_cancel.canceled && !after_cancel.consumed);
    assert!(!store.has_active(&db, now).await.unwrap());
}

#[tokio::test]
async fn interactive_sync_queue_coalescing_recovery_backoff_and_capacity() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    let store = InteractiveSyncQueueStore::new();
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    let mk = |key: &str| InteractiveSyncJob {
        key: key.to_owned(),
        owner_user_id: 123,
        reply_chat_id: 123,
        subscription_id: None,
        target_fingerprint: None,
        initial_publication: false,
        kind: "manual".to_owned(),
        attempts: 0,
        previous_group_key: None,
    };

    assert_eq!(
        store.enqueue(&db, mk("owner:1")).await.unwrap(),
        InteractiveSyncEnqueueResult::Added
    );
    assert_eq!(
        store.enqueue(&db, mk("owner:1")).await.unwrap(),
        InteractiveSyncEnqueueResult::AlreadyQueued
    );
    let claimed = store.claim_at(&db, now).await.unwrap().unwrap();
    assert_eq!(claimed.key, "owner:1");
    assert_eq!(
        store.enqueue(&db, mk("owner:1")).await.unwrap(),
        InteractiveSyncEnqueueResult::AlreadyQueued
    );
    assert!(store.claim_at(&db, now).await.unwrap().is_none());

    // Recover restores running job after restart
    store.recover(&db).await.unwrap();
    let recovered = store.claim_at(&db, now).await.unwrap().unwrap();
    assert_eq!(recovered.key, "owner:1");

    // Retry backs off 10s without blocking second job
    store.enqueue(&db, mk("owner:2")).await.unwrap();
    store.finish_at(&db, recovered, true, now).await.unwrap();
    let next = store.claim_at(&db, now).await.unwrap().unwrap();
    assert_eq!(next.key, "owner:2");
    store.finish_at(&db, next, false, now).await.unwrap();
    assert!(store
        .claim_at(&db, now + Duration::seconds(9))
        .await
        .unwrap()
        .is_none());
    let retried = store
        .claim_at(&db, now + Duration::seconds(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retried.attempts, 1);
    store.finish_at(&db, retried, false, now).await.unwrap();

    // Fill to 256 capacity
    for i in 0..InteractiveSyncQueueStore::CAPACITY {
        assert_eq!(
            store.enqueue(&db, mk(&format!("k:{i}"))).await.unwrap(),
            InteractiveSyncEnqueueResult::Added
        );
    }
    assert_eq!(
        store.enqueue(&db, mk("excess")).await.unwrap(),
        InteractiveSyncEnqueueResult::Full
    );
    assert_eq!(
        store.enqueue(&db, mk("k:0")).await.unwrap(),
        InteractiveSyncEnqueueResult::AlreadyQueued
    );
}

#[tokio::test]
async fn owner_and_post_settings_collate_binary_and_rolling_upgrade() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("state.db");
    {
        let conn = open_rw_create(&db, 5_000, true).unwrap();
        // Minimal legacy schema missing optional columns
        conn.execute_batch(
            "CREATE TABLE subscriptions(
                subscription_id TEXT PRIMARY KEY,
                owner_user_id INTEGER NOT NULL,
                region_id TEXT NOT NULL,
                address_label TEXT NOT NULL,
                street TEXT NOT NULL,
                house TEXT NOT NULL,
                post_appearance_settings_json TEXT
             );
             INSERT INTO subscriptions VALUES(
                'owned', 42, 'kyiv', 'вул. Тестова, 1 (без адреси)', 'вул. Тестова', '1',
                '{\"imageTemplateId\":\"dark\",\"headerText\":\"Hello\"}'
             );",
        )
        .unwrap();
    }

    let owner_store = TelegramWebAppSubscriptionOwnerStore::new();
    assert!(owner_store.is_owner(&db, "owned", 42).await.unwrap());
    assert!(!owner_store.is_owner(&db, "OWNED", 42).await.unwrap()); // COLLATE BINARY!
    assert!(!owner_store.is_owner(&db, "owned", 43).await.unwrap());

    let settings_store = PostSettingsStore::new();
    let PostSettingsLoadResult::Success(info) = settings_store.load(&db, "owned").await.unwrap()
    else {
        panic!("expected success");
    };
    assert_eq!(info.address_label, "вул. Тестова, 1");
    assert!(!info.is_group_only_subscription);
    {
        let conn = open_rw_create(&db, 5_000, true).unwrap();
        conn.execute_batch(
            "ALTER TABLE subscriptions ADD COLUMN manual_group_key TEXT;
             INSERT INTO subscriptions VALUES(
                'queue', 42, 'dnipro', 'Дніпропетровська обл., Група 18.1', '', '', NULL, 'GPV18.1'
             );",
        )
        .unwrap();
    }
    let PostSettingsLoadResult::Success(queue) = settings_store.load(&db, "queue").await.unwrap()
    else {
        panic!("expected a manually selected queue");
    };
    assert!(queue.is_group_only_subscription);
    assert_eq!(info.destination_label, "Підключений чат");
    assert_eq!(info.settings.image_template_id, "dark");
    assert_eq!(info.settings.header_text.as_deref(), Some("Hello"));
    assert!(info.preferences.enabled);
    assert!(info.preferences.notify_on_schedule_changes);
    assert!(info.preferences.notify_on_restoration_time_changes);
    assert!(info.capabilities.schedule_reminders);
    assert!(info.capabilities.house_outage_notifications);

    assert!(matches!(
        settings_store.load(&db, "OWNED").await.unwrap(),
        PostSettingsLoadResult::SubscriptionNotFound { .. }
    ));
}

#[tokio::test]
async fn webapp_submissions_fail_closed_cap_16_expiry_and_rejection_finality() {
    let tmp = TempDir::new().unwrap();
    let db = TelegramWebAppSubmissionStore::resolve_database_path(tmp.path()).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    let id = |launch: &str| SubmissionLaunchIdentity {
        user_id: 42,
        launch_id: launch.to_owned(),
        scope: "catalog".to_owned(),
        subscription_id: String::new(),
        expires_at_utc: now + Duration::minutes(15),
    };

    // Missing webapp-inbox/ MUST fail closed without creating directory
    let err = TelegramWebAppSubmissionStore::enqueue(&db, id("l0"), "{}".to_owned(), now)
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::DirectoryNotFound(_)));
    assert!(!db.parent().unwrap().exists());

    std::fs::create_dir_all(db.parent().unwrap()).unwrap();

    // Accepted -> AlreadyAccepted -> Conflict
    assert_eq!(
        TelegramWebAppSubmissionStore::enqueue(&db, id("l0"), "{\"a\":1}".to_owned(), now)
            .await
            .unwrap(),
        TelegramWebAppSubmissionEnqueueResult::Accepted
    );
    assert_eq!(
        TelegramWebAppSubmissionStore::enqueue(&db, id("l0"), "{\"a\":1}".to_owned(), now)
            .await
            .unwrap(),
        TelegramWebAppSubmissionEnqueueResult::AlreadyAccepted
    );
    assert_eq!(
        TelegramWebAppSubmissionStore::enqueue(&db, id("l0"), "{\"a\":2}".to_owned(), now)
            .await
            .unwrap(),
        TelegramWebAppSubmissionEnqueueResult::Conflict
    );

    // 16 pending per user cap
    for i in 1..16 {
        assert_eq!(
            TelegramWebAppSubmissionStore::enqueue(&db, id(&format!("l{i}")), "{}".to_owned(), now)
                .await
                .unwrap(),
            TelegramWebAppSubmissionEnqueueResult::Accepted
        );
    }
    assert_eq!(
        TelegramWebAppSubmissionStore::enqueue(&db, id("l16"), "{}".to_owned(), now)
            .await
            .unwrap(),
        TelegramWebAppSubmissionEnqueueResult::Busy
    );

    // Oversized catalog payload (>8 KiB) rejected
    let big_catalog = format!("{{\"x\":\"{}\"}}", "a".repeat(9000));
    assert!(matches!(
        TelegramWebAppSubmissionStore::enqueue(&db, id("big"), big_catalog, now).await,
        Err(StorageError::InvalidArgument(_))
    ));

    // Semantic rejection is final
    TelegramWebAppSubmissionStore::complete(&db, 42, "l0", false, Some("Rejected!"), now)
        .await
        .unwrap();
    TelegramWebAppSubmissionStore::complete(&db, 42, "l0", true, Some("Late ok"), now)
        .await
        .unwrap();
    let row = TelegramWebAppSubmissionStore::get(&db, 42, "l0", now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "rejected");
    assert_eq!(row.message.as_deref(), Some("Rejected!"));

    // Expired pending row can still be completed by trusted worker receipt
    let after_expiry = now + Duration::minutes(16);
    let exp_row = TelegramWebAppSubmissionStore::get(&db, 42, "l1", after_expiry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(exp_row.status, "expired");
    TelegramWebAppSubmissionStore::complete(&db, 42, "l1", true, Some("Committed"), after_expiry)
        .await
        .unwrap();
    let ok_row = TelegramWebAppSubmissionStore::get(&db, 42, "l1", after_expiry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ok_row.status, "completed");

    // 24h cleanup removes rows expired > 1 day ago
    assert!(
        TelegramWebAppSubmissionStore::get(&db, 42, "l1", after_expiry + Duration::days(2))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn quota_store_serializes_concurrent_reservations_and_settles_idempotently() {
    let tmp = TempDir::new().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();
    let store = Arc::new(TemplateAssistantQuotaStore::new(
        TemplateAssistantQuotaConfig {
            data_directory: tmp.path().to_path_buf(),
            quota_database_file_name: "template-assistant-quota.db".to_owned(),
            daily_token_limit: 100_000,
            time_zone_id: "Europe/Kyiv".to_owned(),
        },
    ));

    // 25 concurrent reservations of 10_000 tokens -> exactly 10 succeed!
    let mut handles = Vec::new();
    for _ in 0..25 {
        let s = Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            s.try_reserve(42, 10_000, now).await.unwrap().reserved
        }));
    }
    let mut reserved_count = 0;
    for h in handles {
        if h.await.unwrap() {
            reserved_count += 1;
        }
    }
    assert_eq!(reserved_count, 10);
    let usage = store.get(42, now).await.unwrap();
    assert_eq!(usage.used_tokens, 100_000);
    assert_eq!(usage.remaining_tokens, 0);

    // Separate user unaffected; settlement is idempotent and rejects over-report
    let attempt = store.try_reserve(43, 70_000, now).await.unwrap();
    let res = attempt.reservation.unwrap();
    assert!(store.settle(&res, 70_001).await.is_err());
    store.settle(&res, 1234).await.unwrap();
    assert_eq!(store.get(43, now).await.unwrap().used_tokens, 1234);
    store.settle(&res, 0).await.unwrap(); // idempotent no-op
    assert_eq!(store.get(43, now).await.unwrap().used_tokens, 1234);

    // Path traversal filename rejected
    let bad_store = TemplateAssistantQuotaStore::new(TemplateAssistantQuotaConfig {
        data_directory: tmp.path().to_path_buf(),
        quota_database_file_name: "../evil.db".to_owned(),
        daily_token_limit: 100_000,
        time_zone_id: "Europe/Kyiv".to_owned(),
    });
    assert!(bad_store.get(42, now).await.is_err());
}

#[tokio::test]
async fn template_assistant_sessions_enforce_owner_cap_and_ttl() {
    let tmp = TempDir::new().unwrap();
    let store = TemplateAssistantSessionStore::new(tmp.path());
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    // Missing DB read returns None without creating file
    assert!(store
        .read(Some(&"A".repeat(43)), now)
        .await
        .unwrap()
        .is_none());
    assert!(!store.database_path().unwrap().exists());

    // Other user's session survives owner 42's eviction
    let other = store.create(99, now).await.unwrap().unwrap();
    let debug_repr = format!("{other:?}");
    assert!(debug_repr.contains("[REDACTED]"));
    assert!(!debug_repr.contains(&other.token));
    let mut tokens = Vec::new();
    for i in 0..70 {
        let s = store
            .create(42, now + Duration::seconds(i))
            .await
            .unwrap()
            .unwrap();
        tokens.push(s.token);
    }
    let check = now + Duration::seconds(80);
    assert_eq!(
        store
            .read(Some(&other.token), check)
            .await
            .unwrap()
            .unwrap()
            .user_id,
        99
    );
    // Oldest 6 of user 42 evicted; newest 64 kept
    for old in &tokens[0..6] {
        assert!(store.read(Some(old), check).await.unwrap().is_none());
    }
    assert_eq!(
        store
            .read(Some(tokens.last().unwrap()), check)
            .await
            .unwrap()
            .unwrap()
            .user_id,
        42
    );
    // Expires after 12h
    assert!(store
        .read(Some(tokens.last().unwrap()), now + Duration::hours(13))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn read_only_stores_gracefully_handle_empty_uninitialized_sqlite_file() {
    let tmp = TempDir::new().unwrap();
    let empty_db = tmp.path().join("empty.db");
    {
        let conn = open_rw_create(&empty_db, 5_000, false).unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();
    }
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();

    let post_res = PostSettingsStore::new()
        .load(&empty_db, "sub-1")
        .await
        .unwrap();
    assert!(matches!(
        post_res,
        PostSettingsLoadResult::SubscriptionNotFound { .. }
    ));

    let is_owner = TelegramWebAppSubscriptionOwnerStore::new()
        .is_owner(&empty_db, "sub-1", 42)
        .await
        .unwrap();
    assert!(!is_owner);

    let read_store = ResolvedAddressScheduleReadStore::new();
    assert!(read_store
        .load_current_publication(&empty_db, "sub-1", Some(42))
        .await
        .unwrap()
        .is_none());
    assert!(read_store
        .load_by_subscription(&empty_db, "sub-1", Some(now))
        .await
        .unwrap()
        .is_empty());
    assert!(read_store
        .load_latest_by_subscription(&empty_db, "sub-1")
        .await
        .unwrap()
        .is_none());
    assert!(read_store
        .load_boundary_baselines(&empty_db, "sub-1", now, CancellationToken::new())
        .await
        .unwrap()
        .is_empty());

    let session_store = TemplateAssistantSessionStore::new(tmp.path());
    let session_db = session_store.database_path().unwrap();
    std::fs::create_dir_all(session_db.parent().unwrap()).unwrap();
    {
        let conn = open_rw_create(&session_db, 5_000, false).unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();
    }
    assert!(session_store
        .read(Some(&"B".repeat(43)), now)
        .await
        .unwrap()
        .is_none());
}
