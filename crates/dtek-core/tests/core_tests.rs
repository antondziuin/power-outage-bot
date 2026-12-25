use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc, Weekday};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use dtek_core::audit_payload::{EncodedAuditPayload, ResolvedAuditPayload};
use dtek_core::auth::{
    InitDataValidationConfig, TelegramWebAppInitDataValidator, TelegramWebAppLaunchToken,
};
use dtek_core::comparers::{compare_house_numbers, compare_outage_groups};
use dtek_core::config::{
    load_snapshot_config, load_webapp_config, load_worker_config,
    strip_json_comments_and_trailing_commas, worker_redaction_secrets, AppEnvironment, ConfigNode,
    TelegramWebAppAuthOptions, DTEK_CONFIG_FILE_ENV,
};
use dtek_core::display::{
    DayCaptionBuildResult, ScheduleCaptionBuilder, ScheduleChangeTimeSnapshot,
    ScheduleNotificationTimeHelper, SubscriptionDisplayLabel,
};
use dtek_core::models::{
    ChannelSubscriptionState, DayMessageState, DtekDataApiDataStatus, DtekDataApiRegionSchedule,
    DtekDataApiSubscription, HalfHourState, HourState, HouseOutageObservation,
    PostAppearanceSettings, QuietHoursRange, SetupStep,
};
use dtek_core::proxy::{ProviderProxy, REQUIRED_ENV_VAR, URL_ENV_VAR};
use dtek_core::regions::{
    is_oe_region, source_id_for_region, supports_address_collection, try_get_oe_region,
    webapp_source_id_for_region, OE_OUTAGE_REGIONS,
};
use dtek_core::schedule::{
    PublishDeduplicationHelper, RegionalScheduleWatch, RegionalWatchObservationKind,
    ScheduleChangeBaseline, ScheduleReminderPlanner,
};
use dtek_core::text::{
    compute_levenshtein_distance, normalize_compact_search_text, normalize_search_text,
    suggest_values, suggest_values_prefer_contains,
};
use dtek_core::time::{
    audit_utc_ticks, datetime_to_dotnet_ticks, dotnet_ticks_to_datetime, format_iso8601_o,
    format_ukrainian_day_month_year, local_day_epoch, local_to_utc_lenient,
    resolve_timezone_or_kyiv, try_resolve_timezone, ukrainian_month_genitive, ukrainian_weekday,
    DOTNET_UNIX_EPOCH_TICKS, KYIV_TZ,
};
use dtek_core::CoreError;

// ============================================================================
// 1. Config Loader & Options Tests
// ============================================================================

#[test]
fn config_precedence_env_beats_deployment_file_beats_appsettings() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("appsettings.json"),
        r#"{
            // Line comment with URL "https://example.com"
            "TelegramChannelOutageBot": {
                "BotToken": "base-token",
                "SyncIntervalMinutes": 5,
                "AdminUserIds": [100, 200],
                "RegionSources": {
                    "kyiv_obl": "https://www.dtek-krem.com.ua/ua/shutdowns",
                    "ivano-frankivsk": "https://example.com/if.json",
                },
            },
            /* Block comment */
            "DtekDataApi": {
                "Enabled": false,
                "ServiceToken": "dtek_service_base",
            },
        }"#,
    )
    .unwrap();

    std::fs::write(
        dir.path().join("appsettings.Staging.json"),
        r#"{
            "TelegramChannelOutageBot": {
                "BotToken": "staging-token",
                "SyncIntervalMinutes": 10
            }
        }"#,
    )
    .unwrap();

    let external_path = dir.path().join("external-secret.json");
    std::fs::write(
        &external_path,
        r#"{
            "TelegramChannelOutageBot": {
                "BotToken": "external-token",
                "SyncIntervalMinutes": 15,
                "OpenAiApiKey": "sk-external"
            },
            "DtekDataApi": {
                "Enabled": true,
                "ServiceToken": "dtek_service_ext"
            }
        }"#,
    )
    .unwrap();

    let mut env = HashMap::new();
    env.insert("DOTNET_ENVIRONMENT".to_string(), "Staging".to_string());
    env.insert(
        DTEK_CONFIG_FILE_ENV.to_string(),
        external_path.display().to_string(),
    );
    // Env var re-override MUST win over DTEK_CONFIG_FILE (case-insensitive too!).
    env.insert(
        "telegramchanneloutagebot__syncintervalminutes".to_string(),
        "25".to_string(),
    );
    env.insert(
        "TelegramChannelOutageBot__AdminUserIds__0".to_string(),
        "100001".to_string(),
    );
    env.insert(
        "TelegramChannelOutageBot__AdminUserIds__1".to_string(),
        "100002".to_string(),
    );
    env.insert(
        "TelegramChannelOutageBot__RegionSources__kyiv_obl".to_string(),
        "https://override.local/krem".to_string(),
    );

    let loaded = load_worker_config(dir.path(), &env).unwrap();
    assert_eq!(loaded.environment, AppEnvironment::Staging);
    assert_eq!(loaded.bot.bot_token, "external-token");
    assert_eq!(loaded.bot.sync_interval_minutes, 25);
    assert_eq!(loaded.bot.admin_user_ids, vec![100001, 100002]);
    assert_eq!(
        loaded
            .bot
            .region_sources
            .get("kyiv_obl")
            .map(String::as_str),
        Some("https://override.local/krem")
    );
    assert_eq!(
        loaded
            .bot
            .region_sources
            .get("ivano-frankivsk")
            .map(String::as_str),
        Some("https://example.com/if.json")
    );
    assert!(loaded.data_api.enabled);
    assert_eq!(loaded.data_api.service_token, "dtek_service_ext");

    let secrets = worker_redaction_secrets(&loaded.bot, &loaded.data_api);
    assert!(secrets.contains(&"external-token".to_string()));
    assert!(secrets.contains(&"sk-external".to_string()));
    assert!(secrets.contains(&"dtek_service_ext".to_string()));
}

#[test]
fn config_rejects_relative_and_missing_dtek_config_file() {
    let dir = TempDir::new().unwrap();
    for bad in [
        "relative.json",
        "./cfg.json",
        r"C:drive-relative.json",
        r"\root-rel.json",
    ] {
        let mut env = HashMap::new();
        env.insert(DTEK_CONFIG_FILE_ENV.to_string(), bad.to_string());
        let err = load_worker_config(dir.path(), &env).unwrap_err();
        assert!(
            matches!(err, CoreError::RelativeConfigFile),
            "expected RelativeConfigFile for '{bad}', got {err:?}"
        );
    }

    let missing_abs = dir.path().join("does-not-exist.json");
    let mut env = HashMap::new();
    env.insert(
        DTEK_CONFIG_FILE_ENV.to_string(),
        missing_abs.display().to_string(),
    );
    let err = load_worker_config(dir.path(), &env).unwrap_err();
    assert!(matches!(err, CoreError::ConfigFile { .. }));
}

#[test]
fn config_webapp_production_auth_guards_and_template_assistant_null_bool() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("appsettings.json"),
        r#"{
            "TemplateAssistant": {
                "Enabled": null,
                "ApiKey": ""
            }
        }"#,
    )
    .unwrap();

    // Production without auth and without AllowUnauthenticated MUST fail closed.
    let mut prod_env = HashMap::new();
    prod_env.insert(
        "ASPNETCORE_ENVIRONMENT".to_string(),
        "Production".to_string(),
    );
    assert!(load_webapp_config(dir.path(), &prod_env).is_err());

    // Production with auth enabled but missing keys MUST fail closed.
    prod_env.insert(
        "TelegramWebAppAuth__Enabled".to_string(),
        "true".to_string(),
    );
    assert!(load_webapp_config(dir.path(), &prod_env).is_err());

    // Production with auth enabled + valid derived keys succeeds, forces RestrictHistoryDatabasePaths=true,
    // keeps TemplateAssistant.Enabled=true despite JSON null, and falls back to OPENAI_API_KEY.
    let init_key = TelegramWebAppLaunchToken::encode(
        &TelegramWebAppLaunchToken::derive_init_data_secret("bot:123").unwrap(),
    );
    let launch_key = TelegramWebAppLaunchToken::encode(
        &TelegramWebAppLaunchToken::derive_signing_key("bot:123").unwrap(),
    );
    prod_env.insert("TelegramWebAppAuth__InitDataSecret".to_string(), init_key);
    prod_env.insert(
        "TelegramWebAppAuth__LaunchSigningKey".to_string(),
        launch_key,
    );
    prod_env.insert("OPENAI_API_KEY".to_string(), "sk-from-env".to_string());

    let loaded = load_webapp_config(dir.path(), &prod_env).unwrap();
    assert!(loaded.auth.enabled);
    assert!(loaded.webapp.restrict_history_database_paths);
    assert!(loaded.template_assistant.enabled);
    assert_eq!(loaded.template_assistant.api_key, "sk-from-env");
    // Default DataApiSourceIds includes all 12 OE regions + mykolaiv_obl.
    assert_eq!(
        loaded
            .webapp
            .data_api_source_ids
            .get("mykolaiv_obl")
            .map(String::as_str),
        Some("mykolaiv")
    );
    assert_eq!(
        loaded
            .webapp
            .data_api_source_ids
            .get("lviv")
            .map(String::as_str),
        Some("oe-lviv")
    );
}

#[test]
fn config_loads_real_repo_worker_appsettings() {
    let example_config =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/worker.example.json");
    assert!(example_config.is_file(), "missing {}", example_config.display());
    let dir = TempDir::new().unwrap();
    let mut env = HashMap::new();
    env.insert(
        DTEK_CONFIG_FILE_ENV.to_string(),
        example_config.display().to_string(),
    );
    let loaded = load_worker_config(dir.path(), &env).unwrap();
    assert_eq!(loaded.bot.time_zone_id, "Europe/Kyiv");
    assert_eq!(loaded.bot.region_sources.len(), 18);
    assert_eq!(loaded.bot.region_affiliations.len(), 18);
    assert!(loaded.bot.admin_user_ids.is_empty());
}

#[test]
fn config_snapshot_loads_cleanly() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("appsettings.json"),
        r#"{ "ScheduleSnapshotGenerator": { "RenderTimeoutSeconds": 75 } }"#,
    )
    .unwrap();
    let env = HashMap::new();
    let loaded = load_snapshot_config(dir.path(), &env).unwrap();
    assert_eq!(loaded.generator.render_timeout_seconds, 75);
    assert_eq!(loaded.generator.schedule_image_renderer, "Chromium");
}

#[test]
fn json_comment_stripper_preserves_urls_inside_strings() {
    let raw = r#"{ "url": "https://example.com//path/*not-comment*/", /* real */ "x": [1, 2,], }"#;
    let cleaned = strip_json_comments_and_trailing_commas(raw);
    let parsed: serde_json::Value = serde_json::from_str(&cleaned).unwrap();
    assert_eq!(parsed["url"], "https://example.com//path/*not-comment*/");
    assert_eq!(parsed["x"], json!([1, 2]));
}

// ============================================================================
// 2. ProviderProxy Fail-Closed Tests
// ============================================================================

#[test]
fn provider_proxy_validation_and_zero_secret_leakage() {
    // Unset + not required -> None
    assert!(ProviderProxy::read_endpoint_from(|_| None)
        .unwrap()
        .is_none());

    // Required + unset -> fail closed
    let err = ProviderProxy::read_endpoint_from(|k| match k {
        REQUIRED_ENV_VAR => Some("true".to_string()),
        _ => None,
    })
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "A provider proxy is required but not configured."
    );

    // Invalid required boolean
    for bad_bool in ["1", "0", "yes", "perhaps"] {
        let err = ProviderProxy::read_endpoint_from(|k| match k {
            REQUIRED_ENV_VAR => Some(bad_bool.to_string()),
            _ => None,
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Provider proxy requirement must be true or false."
        );
    }

    // Valid endpoints
    let ep = ProviderProxy::validate_endpoint_str("http://127.0.0.1:18890").unwrap();
    assert_eq!(ep.port(), 18890);
    assert_eq!(ep.without_trailing_slash(), "http://127.0.0.1:18890");
    assert_eq!(
        ProviderProxy::validate_endpoint_str("http://127.0.0.1:80/")
            .unwrap()
            .port(),
        80
    );

    // Invalid endpoints MUST fail and NEVER echo raw URL or credentials
    let secret_cases = [
        "http://secretuser:secretpass@127.0.0.1:18890",
        "https://127.0.0.1:18890",
        "http://localhost:18890",
        "http://[::1]:18890",
        "http://10.0.0.1:18890",
        "http://127.0.0.1:18890/private",
        "http://127.0.0.1:18890/?q=secret",
        "http://127.0.0.1:18890/?",
        "http://127.0.0.1:18890/#frag",
        "http://127.0.0.1:0",
        "http://127.0.0.1:70000",
        " http://127.0.0.1:18890",
        r"http://127.0.0.1:18890\",
    ];
    for bad in secret_cases {
        let err = ProviderProxy::validate_endpoint_str(bad).unwrap_err();
        let msg = err.to_string();
        assert_eq!(
            msg,
            "Provider proxy must be a credentialless HTTP IPv4 loopback endpoint."
        );
        assert!(!msg.contains("secretuser"));
        assert!(!msg.contains("secretpass"));
        assert!(!msg.contains("18890"));
    }
}

#[test]
fn provider_proxy_chrome_launch_options_idempotent_and_scrubs_env() {
    let mut env = BTreeMap::new();
    env.insert("No_Proxy".to_string(), "*".to_string());
    let inherited = vec![
        "HTTP_PROXY".to_string(),
        "https_proxy".to_string(),
        "UNRELATED".to_string(),
    ];
    let args = vec![
        "--no-sandbox".to_string(),
        "--proxy-server=http://evil:9999".to_string(),
        "-proxy-server=http://evil2:8888".to_string(),
        "--Proxy-Server=http://evil3:7777".to_string(),
        "--enable-quic".to_string(),
        "-enable-quic".to_string(),
        "--no-proxy-server".to_string(),
    ];
    let read = |k: &str| match k {
        URL_ENV_VAR => Some("http://127.0.0.1:18890/".to_string()),
        _ => None,
    };

    let once =
        ProviderProxy::apply_chrome_launch_options(args, &mut env, &inherited, read).unwrap();
    let twice =
        ProviderProxy::apply_chrome_launch_options(once.clone(), &mut env, &inherited, read)
            .unwrap();
    assert_eq!(once, twice);
    assert!(once.contains(&"--no-sandbox".to_string()));
    assert!(once.contains(&"--proxy-server=http://127.0.0.1:18890".to_string()));
    assert!(once.contains(&"--proxy-bypass-list=<-loopback>".to_string()));
    assert!(
        once.contains(&"--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1".to_string())
    );
    assert!(!once.iter().any(|a| a.contains('\"')));
    assert!(once.contains(&"--disable-quic".to_string()));
    assert!(!once.iter().any(|a| a.contains("evil")));
    assert!(!once.contains(&"--enable-quic".to_string()));
    assert!(!once.contains(&"-enable-quic".to_string()));
    assert!(!once.contains(&"--no-proxy-server".to_string()));

    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "No_Proxy",
    ] {
        assert_eq!(env.get(var).map(String::as_str), Some(""));
    }
    assert!(!env.contains_key("UNRELATED"));
}

#[tokio::test]
async fn provider_proxy_reqwest_routes_loopback_via_proxy_and_fails_closed_on_407() {
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits = Arc::new(AtomicUsize::new(0));

    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_hits_clone = Arc::clone(&origin_hits);
    let origin_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = origin_listener.accept().await {
            origin_hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        }
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits_clone = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = proxy_listener.accept().await {
            proxy_hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
        }
    });

    let proxy_url = format!("http://127.0.0.1:{}", proxy_addr.port());
    let client = ProviderProxy::create_reqwest_builder_from(
        |k| match k {
            URL_ENV_VAR => Some(proxy_url.clone()),
            REQUIRED_ENV_VAR => Some("true".to_string()),
            _ => None,
        },
        false,
    )
    .unwrap()
    .build()
    .unwrap();

    let resp = client
        .get(format!("http://127.0.0.1:{}/probe", origin_addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 407);
    assert_eq!(proxy_hits.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(origin_hits.load(AtomicOrdering::SeqCst), 0);

    origin_task.abort();
    let _ = proxy_task.await;
}

// ============================================================================
// 3. Time, DST & Ukrainian Locale Tests
// ============================================================================

#[test]
fn time_dotnet_ticks_audit_udf_and_iso8601_o() {
    let epoch = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap();
    assert_eq!(datetime_to_dotnet_ticks(epoch), DOTNET_UNIX_EPOCH_TICKS);
    assert_eq!(
        dotnet_ticks_to_datetime(DOTNET_UNIX_EPOCH_TICKS),
        Some(epoch)
    );

    let sample = DateTime::parse_from_rfc3339("2026-01-15T12:34:56.1234567+00:00")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        format_iso8601_o(sample),
        "2026-01-15T12:34:56.1234567+00:00"
    );
    let ticks = audit_utc_ticks(Some("2026-01-15T12:34:56.1234567+00:00")).unwrap();
    assert_eq!(ticks, datetime_to_dotnet_ticks(sample));
    assert_eq!(
        audit_utc_ticks(Some("2026-01-15T14:34:56.1234567+02:00")),
        Some(ticks)
    );
    assert_eq!(
        audit_utc_ticks(Some("2026-01-15T12:34:56.1234567Z")),
        Some(ticks)
    );

    // Reject missing offset, lowercase t/z, blank
    assert_eq!(audit_utc_ticks(None), None);
    assert_eq!(audit_utc_ticks(Some("")), None);
    assert_eq!(audit_utc_ticks(Some("2026-01-15T12:34:56")), None);
    assert_eq!(audit_utc_ticks(Some("2026-01-15 12:34:56Z")), None);
    assert_eq!(audit_utc_ticks(Some("2026-01-15t12:34:56Z")), None);
    assert_eq!(audit_utc_ticks(Some("2026-01-15T12:34:56z")), None);
}

#[test]
fn time_kyiv_dst_spring_gap_and_autumn_overlap() {
    assert_eq!(try_resolve_timezone("FLE Standard Time").unwrap(), KYIV_TZ);
    assert_eq!(try_resolve_timezone("Europe/Kiev").unwrap(), KYIV_TZ);
    assert!(try_resolve_timezone("").is_err());
    assert!(try_resolve_timezone("   ").is_err());
    assert!(try_resolve_timezone("Invalid/Zone").is_err());
    assert_eq!(resolve_timezone_or_kyiv(""), KYIV_TZ);

    // 2026-03-29: Kyiv springs forward 03:00 -> 04:00 (03:30 is in the gap).
    // C# ScheduleReminderPlanner.ToUtc uses offset from 6h earlier (EET +02:00) -> 01:30Z.
    let spring_gap = NaiveDate::from_ymd_opt(2026, 3, 29)
        .unwrap()
        .and_hms_opt(3, 30, 0)
        .unwrap();
    assert_eq!(
        local_to_utc_lenient(spring_gap, KYIV_TZ),
        Utc.with_ymd_and_hms(2026, 3, 29, 1, 30, 0).unwrap()
    );

    // 2026-10-25: Kyiv falls back 04:00 -> 03:00 (03:30 occurs twice: 00:30Z EEST and 01:30Z EET).
    // C# picks max offset (+03:00) = earlier instant 00:30Z so reminders are never lost!
    let autumn_overlap = NaiveDate::from_ymd_opt(2026, 10, 25)
        .unwrap()
        .and_hms_opt(3, 30, 0)
        .unwrap();
    assert_eq!(
        local_to_utc_lenient(autumn_overlap, KYIV_TZ),
        Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap()
    );

    // Ukrainian locale verification (Friday U+02BC!).
    assert_eq!(ukrainian_weekday(Weekday::Fri), "п\u{02bc}ятниця");
    assert_eq!(ukrainian_month_genitive(1), "січня");
    assert_eq!(
        format_ukrainian_day_month_year(NaiveDate::from_ymd_opt(2026, 5, 9).unwrap()),
        "9 травня 2026"
    );
}

// ============================================================================
// 4. Regions & Comparers Tests
// ============================================================================

#[test]
fn chernivtsi_uses_numbered_queues_in_both_pickers() {
    let fact = serde_json::json!({"data":{"123":{"GPV12":{"1":"no"}, "GPV2":{"1":"yes"}, "GPV13":{"1":"no"}, "GPV1.1":{"1":"no"}}}});
    let groups = |id| dtek_core::schedule::active_group_keys(id, &fact, &serde_json::Value::Null);
    assert_eq!(groups("eos-chernivtsi"), ["GPV2", "GPV12"]);
    assert_eq!(groups("eos-volyn"), ["GPV1.1"]);
}

#[test]
fn regions_and_comparers_match_csharp() {
    assert_eq!(OE_OUTAGE_REGIONS.len(), 18);
    for region in OE_OUTAGE_REGIONS {
        assert_eq!(
            source_id_for_region(region.region_id),
            Some(region.source_id)
        );
        assert_eq!(
            webapp_source_id_for_region(region.region_id),
            Some(region.source_id)
        );
        assert!(!supports_address_collection(Some(region.region_id)));
    }
    assert_eq!(source_id_for_region("mykolaiv_eos"), Some("eos-mykolaiv"));
    assert_eq!(source_id_for_region("chernivtsi"), Some("eos-chernivtsi"));
    assert!(is_oe_region(Some("IVANO-FRANKIVSK")));
    assert_eq!(
        try_get_oe_region(Some("lviv")).unwrap().source_id,
        "oe-lviv"
    );
    assert_eq!(source_id_for_region("k"), Some("dtek-kyiv"));
    assert_eq!(source_id_for_region("kyiv_obl"), Some("dtek-kyiv-oblast"));
    assert_eq!(source_id_for_region("mykolaiv_obl"), None);
    assert_eq!(
        webapp_source_id_for_region("mykolaiv_obl"),
        Some("mykolaiv")
    );
    assert!(supports_address_collection(Some("dnipro")));
    assert!(!supports_address_collection(Some("lviv")));

    let mut groups = [
        "GPV1.10",
        "GPV1.2",
        "GPV10.1",
        "GPV2.1",
        "text-only",
        "ГПВ 1.1",
        "Група №1.2",
        "GPV1.100000000000000000000000000000",
    ];
    groups.sort_by(|a, b| compare_outage_groups(a, b));
    assert_eq!(groups[0], "ГПВ 1.1");
    assert_eq!(groups[1], "GPV1.2");
    assert_eq!(groups[2], "Група №1.2");
    assert_eq!(groups[3], "GPV1.10");
    assert_eq!(groups[4], "GPV1.100000000000000000000000000000");
    assert_eq!(groups[5], "GPV2.1");
    assert_eq!(groups[6], "GPV10.1");
    assert_eq!(groups[7], "text-only");

    let mut houses = ["10Б", "10", "2", "1/2", "1-А", "1", "10А", "100"];
    houses.sort_by(|a, b| compare_house_numbers(a, b));
    assert_eq!(houses, ["1", "1-А", "1/2", "2", "10", "10А", "10Б", "100"]);
    assert_eq!(compare_house_numbers(" 10 а ", "10А"), Ordering::Equal);
}

// ============================================================================
// 5. DTA1 Audit Payload Codec Tests
// ============================================================================

#[test]
fn dta1_compress_roundtrip_and_rejection_guards() {
    // < 512 bytes stays plain TEXT
    let small = "{\"a\":1}";
    assert_eq!(
        ResolvedAuditPayload::compress(small).unwrap(),
        EncodedAuditPayload::Text(small.to_string())
    );

    // >= 512 bytes repetitive JSON compresses to DTA1 frame
    let large = format!("{{\"items\":[{}]}}", vec!["\"Київ-GPV1.1\""; 80].join(","));
    assert!(large.len() >= 512);
    let encoded = ResolvedAuditPayload::compress(&large).unwrap();
    let EncodedAuditPayload::Dta1(ref frame) = encoded else {
        panic!("expected DTA1 compression");
    };
    assert_eq!(&frame[0..4], b"DTA1");
    assert_eq!(
        i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize,
        large.len()
    );
    assert_eq!(
        i32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]) as usize,
        frame.len() - 12
    );
    assert_eq!(ResolvedAuditPayload::decode(&encoded).unwrap(), large);

    // Reject bad magic
    assert!(matches!(
        ResolvedAuditPayload::decode_bytes(b"BAD1\x00\x02\x00\x00\x00\x00\x00\x00"),
        Err(CoreError::UnsupportedAuditPayloadFormat)
    ));

    // Reject trailing decompressed data (decompression bomb check!)
    let real_payload = vec![b'a'; 1024];
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&real_payload).unwrap();
    let zbytes = enc.finish().unwrap();
    let mut forged = Vec::new();
    forged.extend_from_slice(b"DTA1");
    forged.extend_from_slice(&(600_i32).to_le_bytes()); // claim only 600 bytes, actual is 1024!
    forged.extend_from_slice(&(zbytes.len() as i32).to_le_bytes());
    forged.extend_from_slice(&zbytes);
    assert!(matches!(
        ResolvedAuditPayload::decode_bytes(&forged),
        Err(CoreError::AuditPayloadTrailingData)
    ));

    // Reject > 16 MiB declared length
    let mut huge_header = Vec::new();
    huge_header.extend_from_slice(b"DTA1");
    huge_header.extend_from_slice(&(17 * 1024 * 1024_i32).to_le_bytes());
    huge_header.extend_from_slice(&(zbytes.len() as i32).to_le_bytes());
    huge_header.extend_from_slice(&zbytes);
    assert!(matches!(
        ResolvedAuditPayload::decode_bytes(&huge_header),
        Err(CoreError::InvalidAuditPayloadLength)
    ));

    // Reject truncated zlib stream (and OOM-safe header claiming 16 MiB with tiny truncated body)
    let mut truncated = Vec::new();
    truncated.extend_from_slice(b"DTA1");
    truncated.extend_from_slice(&(16 * 1024 * 1024_i32).to_le_bytes());
    let short_z = &zbytes[..zbytes.len().min(6)];
    truncated.extend_from_slice(&(short_z.len() as i32).to_le_bytes());
    truncated.extend_from_slice(short_z);
    assert!(matches!(
        ResolvedAuditPayload::decode_bytes(&truncated),
        Err(CoreError::AuditPayloadIo(_))
    ));

    // Reject valid zlib whose actual uncompressed length is smaller than declared length
    let mut short_declared = Vec::new();
    short_declared.extend_from_slice(b"DTA1");
    short_declared.extend_from_slice(&(2048_i32).to_le_bytes());
    short_declared.extend_from_slice(&(zbytes.len() as i32).to_le_bytes());
    short_declared.extend_from_slice(&zbytes);
    assert!(matches!(
        ResolvedAuditPayload::decode_bytes(&short_declared),
        Err(CoreError::AuditPayloadIo(_))
    ));
}

// ============================================================================
// 6. HMAC Launch Token & Telegram initData Validator Tests
// ============================================================================

#[test]
fn hmac_derived_keys_match_dotnet_golden_vectors() {
    let launch_key = TelegramWebAppLaunchToken::derive_signing_key("123456:TEST_TOKEN").unwrap();
    assert_eq!(
        hex::encode(launch_key),
        "15826af1fed9d3b6a5e9659140819ab43b6d35c1beabab0c5836fbd6768a4a7c"
    );
    let init_key = TelegramWebAppLaunchToken::derive_init_data_secret("123456:TEST_TOKEN").unwrap();
    assert_eq!(
        hex::encode(init_key),
        "dbde20c3dddae843ef58c34c5c66f6e418bfe60a14f67ec7006c4e90e7bf3c71"
    );

    let auth = TelegramWebAppAuthOptions {
        bot_token: "123456:TEST_TOKEN".to_string(),
        ..Default::default()
    };
    assert_eq!(auth.resolve_init_data_secret(), Some(init_key));
    assert_eq!(auth.resolve_launch_signing_key(), Some(launch_key));
}

#[test]
fn launch_token_issue_validate_and_security_rejections() {
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let bot_token = "123456:TEST_TOKEN";

    let catalog_tok = TelegramWebAppLaunchToken::issue(bot_token, 42, None, now, None).unwrap();
    let id = TelegramWebAppLaunchToken::try_validate(Some(&catalog_tok), bot_token, now).unwrap();
    assert_eq!(id.user_id, 42);
    assert_eq!(id.scope, TelegramWebAppLaunchToken::CATALOG_SCOPE);
    assert_eq!(id.subscription_id, "");

    let sub_tok =
        TelegramWebAppLaunchToken::issue(bot_token, 42, Some("sub-1"), now, None).unwrap();
    let id2 = TelegramWebAppLaunchToken::try_validate(Some(&sub_tok), bot_token, now).unwrap();
    assert_eq!(id2.scope, TelegramWebAppLaunchToken::SUBSCRIPTION_SCOPE);
    assert_eq!(id2.subscription_id, "sub-1");

    // Expired at exact expiry timestamp
    let expired_at = now + Duration::seconds(TelegramWebAppLaunchToken::LIFETIME_SECONDS);
    assert!(
        TelegramWebAppLaunchToken::try_validate(Some(&sub_tok), bot_token, expired_at).is_none()
    );

    // Wrong bot token
    assert!(TelegramWebAppLaunchToken::try_validate(Some(&sub_tok), "other:token", now).is_none());

    // Invalid user_id bounds
    assert!(TelegramWebAppLaunchToken::issue(bot_token, 0, None, now, None).is_err());
    assert!(TelegramWebAppLaunchToken::issue(bot_token, 1_i64 << 52, None, now, None).is_err());

    // Duplicate JSON key signed with valid key MUST be rejected!
    let key = TelegramWebAppLaunchToken::derive_signing_key(bot_token).unwrap();
    let nonce = TelegramWebAppLaunchToken::new_launch_id();
    let dup_payload = format!(
        r#"{{"u":1,"u":2,"s":"catalog","b":"","iat":{},"exp":{},"n":"{}"}}"#,
        now.timestamp(),
        now.timestamp() + 60,
        nonce
    );
    let enc_p = TelegramWebAppLaunchToken::encode(dup_payload.as_bytes());
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
    mac.update(format!("v1.{enc_p}").as_bytes());
    let sig = TelegramWebAppLaunchToken::encode(&mac.finalize().into_bytes());
    let forged = format!("v1.{enc_p}.{sig}");
    assert!(TelegramWebAppLaunchToken::try_validate_with_key(Some(&forged), &key, now).is_none());
}

#[test]
fn init_data_validator_valid_and_adversarial_cases() {
    let secret = TelegramWebAppLaunchToken::derive_init_data_secret("123456:TEST_TOKEN").unwrap();
    let cfg = InitDataValidationConfig {
        init_data_secret: secret,
        max_age_seconds: 3600,
        future_skew_seconds: 30,
    };
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    let sign = |pairs: &[(&str, &str)]| -> String {
        let mut sorted = BTreeMap::new();
        for &(k, v) in pairs {
            sorted.insert(k, v);
        }
        let check: String = sorted
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut mac = Hmac::<Sha256>::new_from_slice(&secret).unwrap();
        mac.update(check.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    };

    let auth_date = (now.timestamp() - 60).to_string();
    let user_raw = r#"{"id":100001,"first_name":"Тест"}"#;
    let hash = sign(&[
        ("auth_date", &auth_date),
        ("query_id", "AAHdF6IQ"),
        ("user", user_raw),
    ]);
    // Percent-encode UTF-8 Cyrillic in user param.
    let user_enc =
        "%7B%22id%22%3A100001%2C%22first_name%22%3A%22%D0%A2%D0%B5%D1%81%D1%82%22%7D";
    let valid = format!("query_id=AAHdF6IQ&user={user_enc}&auth_date={auth_date}&hash={hash}");
    let identity = TelegramWebAppInitDataValidator::try_validate(Some(&valid), &cfg, now).unwrap();
    assert_eq!(identity.user_id, 100001);

    // Duplicate query key rejected
    let dup_query = format!("{valid}&query_id=extra");
    assert!(TelegramWebAppInitDataValidator::try_validate(Some(&dup_query), &cfg, now).is_none());

    // Duplicate JSON key in user object rejected even with valid signature!
    let dup_user = r#"{"id":1,"id":2}"#;
    let dup_hash = sign(&[
        ("auth_date", &auth_date),
        ("query_id", "AAHdF6IQ"),
        ("user", dup_user),
    ]);
    let dup_user_init = format!(
        "query_id=AAHdF6IQ&user=%7B%22id%22%3A1%2C%22id%22%3A2%7D&auth_date={auth_date}&hash={dup_hash}"
    );
    assert!(
        TelegramWebAppInitDataValidator::try_validate(Some(&dup_user_init), &cfg, now).is_none()
    );

    // Raw non-ASCII byte in query rejected
    let raw_non_ascii = format!("query_id=AA&user={user_raw}&auth_date={auth_date}&hash={hash}");
    assert!(
        TelegramWebAppInitDataValidator::try_validate(Some(&raw_non_ascii), &cfg, now).is_none()
    );

    // Expired auth_date rejected
    let later = now + Duration::seconds(4000);
    assert!(TelegramWebAppInitDataValidator::try_validate(Some(&valid), &cfg, later).is_none());
}

// ============================================================================
// 7. Models, Captions, Diffs, Dedup, RegionalWatch, Reminders, Fuzzy Text
// ============================================================================

#[test]
fn house_outage_event_key_matches_dotnet_golden_sha256() {
    let obs = HouseOutageObservation {
        reported: true,
        kind: "emergency".to_string(),
        reason: "Аварія".to_string(),
        sub_type: "Екстрені".to_string(),
        start_text: "10:00".to_string(),
        end_text: "14:00".to_string(),
    };
    assert_eq!(
        obs.event_key(),
        "170a735bd970805462f5a37ac1b2f5ced59c82714c41b3bf347933772740e738"
    );
    assert!(obs.is_emergency());

    let updated = HouseOutageObservation {
        end_text: "16:00".to_string(),
        ..obs.clone()
    };
    assert!(updated.is_only_restoration_time_change_from(Some(&obs)));
    assert_eq!(HouseOutageObservation::default().event_key(), "none");
}

#[test]
fn display_labels_caption_builder_and_utf16_truncation() {
    assert_eq!(
        SubscriptionDisplayLabel::without_legacy_address_suffix(Some("м. Київ (без адреси)  ")),
        "м. Київ"
    );
    assert_eq!(
        SubscriptionDisplayLabel::without_legacy_address_suffix(Some("вул. Хрещатик, 1")),
        "вул. Хрещатик, 1"
    );

    // Friday 2026-06-05 in Kyiv
    let friday = NaiveDate::from_ymd_opt(2026, 6, 5).unwrap();
    let day_epoch = local_day_epoch(friday, KYIV_TZ);
    let schedule = json!({
        "fact": {
            "update": "05.06.2026 08:00",
            "data": {
                day_epoch.to_string(): {
                    "GPV1.1": {
                        "1": "yes", "2": "yes", "3": "no", "4": "first", "5": "maybe"
                    }
                }
            }
        }
    });

    let appearance = PostAppearanceSettings {
        show_outage_duration: true,
        show_total_outage_hours: true,
        ..Default::default()
    };
    let built = ScheduleCaptionBuilder::build(
        &schedule,
        "GPV1.1",
        day_epoch,
        Some("На сьогодні"),
        "м. Київ, вул. Тест <1> & 2",
        None,
        Some("Планові роботи"),
        KYIV_TZ,
        Some(&appearance),
    );
    assert!(built.caption.contains("05.06.2026 (п\u{02bc}ятниця)"));
    assert!(built.caption.contains("вул. Тест &lt;1&gt; &amp; 2"));
    assert!(built.caption.contains("02:00-03:30 (1 год 30 хв)"));
    assert!(built
        .caption
        .contains("Всього без світла: 1 год 30 хв (+1 год можливі)"));
    assert_eq!(
        built.schedule_slots_summary,
        "неповний графік; відключення: 02:00-03:30; можливі: 04:00-05:00"
    );
    assert!(built.has_scheduled_outages);
    assert!(built.has_schedule_data);

    let cells = ScheduleCaptionBuilder::build_half_hour_cells(&schedule, "GPV1.1", day_epoch);
    assert_eq!(cells.len(), 48);
    assert_eq!(&cells[0..10], "0000111022");

    // UTF-16 truncation must NOT split surrogate pair at 1024 boundary:
    // 1023 ASCII 'a' + emoji '📅' (2 UTF-16 units) -> truncated to 1023 'a's!
    let boundary = format!("{}📅tail", "a".repeat(1023));
    let escaped = ScheduleCaptionBuilder::escape_telegram_caption(&boundary);
    assert_eq!(escaped.len(), 1023);
    assert!(!escaped.contains('📅'));
}

#[test]
fn quiet_periods_accept_both_casings_and_keep_legacy_hours_when_empty() {
    let defaults = PostAppearanceSettings::default();
    assert!(!defaults.quiet_hours_enabled);
    assert_eq!(defaults.quiet_ranges().collect::<Vec<_>>(), [(22, 7)]);
    let mut settings: PostAppearanceSettings = serde_json::from_value(json!({
        "quietHoursStart": 23,
        "quietHoursEnd": 9,
        "quietHoursRanges": []
    }))
    .unwrap();
    settings.sync_quiet_hours_legacy();
    assert_eq!(settings.quiet_ranges().collect::<Vec<_>>(), [(23, 9)]);

    let mut settings: PostAppearanceSettings = serde_json::from_value(json!({
        "QuietHoursEnabled": false,
        "QuietHoursRanges": [
            {"Start": 21, "End": 8},
            {"start": 12, "end": 14},
            {"start": 13, "end": 15}
        ]
    }))
    .unwrap();
    settings.sync_quiet_hours_legacy();
    assert_eq!(
        (settings.quiet_hours_start, settings.quiet_hours_end),
        (21, 8)
    );
    assert_eq!(
        settings.quiet_ranges().collect::<Vec<_>>(),
        [(21, 8), (12, 14), (13, 15)]
    );
    let encoded = serde_json::to_string(&settings).unwrap();
    assert_eq!(
        serde_json::from_str::<PostAppearanceSettings>(&encoded).unwrap(),
        settings
    );
    for (start, end, valid) in [
        (23, 0, true),
        (0, 23, true),
        (-1, 3, false),
        (1, 24, false),
        (6, 6, false),
    ] {
        assert_eq!(QuietHoursRange { start, end }.is_valid(), valid);
    }
    assert!(serde_json::from_value::<QuietHoursRange>(json!({"start": 13})).is_err());
}

#[test]
fn all_clear_requires_complete_known_slots_and_verified_group() {
    let epoch = local_day_epoch(NaiveDate::from_ymd_opt(2026, 3, 29).unwrap(), KYIV_TZ);
    let key = epoch.to_string();
    let appearance = PostAppearanceSettings {
        show_group_line: false,
        ..Default::default()
    };
    let build = |root: &serde_json::Value, label: Option<&str>| {
        ScheduleCaptionBuilder::build(
            root,
            "GPV1.1",
            epoch,
            None,
            "Дім",
            label,
            Some("Старий прогноз до 18:25"),
            KYIV_TZ,
            Some(&appearance),
        )
    };
    let mut root = json!({
        "fact": {"data": {key.clone(): {"GPV1.1": {"1": "yes"}}}},
        "preset": {"sch_names": {"GPV1.1": "Черга 1.1"}}
    });
    let partial = build(&root, None);
    assert!(partial.has_schedule_data && !partial.has_complete_schedule);
    assert!(!partial.confirms_no_outages());
    assert!(partial.caption.contains("Графік неповний"));
    assert!(!partial.caption.contains("не очікується"));
    assert!(!partial.schedule_slots_summary.contains("не очікується"));

    for h in 2..=24 {
        root["fact"]["data"][&key]["GPV1.1"][h.to_string()] = json!("yes");
    }
    let clear = build(&root, None);
    assert!(clear.confirms_no_outages());
    assert_ne!(partial.caption_meta_signature, clear.caption_meta_signature);
    assert_eq!(
        DayCaptionBuildResult::strip_status(&clear.schedule_slots_summary),
        ""
    );
    assert!(clear.caption.contains("не очікується"));
    let reference = build(&root, Some("Група 1.1 (довідковий графік)"));
    assert!(reference.has_complete_schedule && reference.reference_only);
    assert!(!reference.confirms_no_outages());
    assert!(reference.caption.starts_with("ℹ️ Орієнтовний графік групи"));
    assert!(!reference.caption.contains("18:25"));
    assert!(!reference.caption.contains("не очікується"));
    assert_eq!(reference.schedule_signature, clear.schedule_signature);
    assert_ne!(
        reference.caption_meta_signature,
        clear.caption_meta_signature
    );
    assert_eq!(build(&root, None), clear);

    root["fact"]["data"][&key]["GPV1.1"]["7"] = json!("new-token");
    let unknown = build(&root, None);
    assert!(!unknown.has_complete_schedule);
    assert!(!unknown.caption.contains("не очікується"));
    let all = ScheduleCaptionBuilder::build_all_groups(&root, epoch, None, "", KYIV_TZ, None);
    assert!(!all.confirms_no_outages());
    assert!(!all.caption.contains("не очікується"));
    root["fact"]["data"][&key]["GPV1.1"]["10"] = json!("no");
    let known = build(&root, None);
    assert!(known.has_scheduled_outages && !known.has_complete_schedule);
    assert!(known.caption.contains("09:00-10:00"));
    assert!(known.caption.contains("Графік неповний"));
    root["referenceOnly"] = json!(true);
    let mixed = build(&root, None);
    assert!(mixed.reference_only && !mixed.has_complete_schedule);
    assert_eq!(
        DayCaptionBuildResult::strip_status(&mixed.schedule_slots_summary),
        DayCaptionBuildResult::strip_status(&known.schedule_slots_summary)
    );
    assert!(
        DayCaptionBuildResult::strip_status(&mixed.schedule_slots_summary).contains("09:00-10:00")
    );
    let after = ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
        Some(&mixed.schedule_slots_summary),
        epoch,
        chrono::DateTime::from_timestamp(epoch + 14 * 3600, 0).unwrap(),
        KYIV_TZ,
    );
    assert!(after.contains("неповний графік") && after.contains("довідковий графік"));
    assert!(!after.contains("не очікується"));
    assert_eq!(DayCaptionBuildResult::strip_status(&after), "");
}

#[test]
fn supplier_windows_require_continuity_and_fallback_keeps_group_times() {
    let epoch = local_day_epoch(NaiveDate::from_ymd_opt(2026, 10, 25).unwrap(), KYIV_TZ);
    let key = epoch.to_string();
    let mut root = json!({
        "fact": {"data": {key.clone(): {"GPV1.1": {}}}},
        "preset": {"sch_names": {"GPV1.1": "Район <1> & 2"}, "time_zone": {}}
    });
    for i in 0..48 {
        let hhmm = |n: i32| format!("{:02}:{:02}", n / 2, (n % 2) * 30);
        root["preset"]["time_zone"][(i + 1).to_string()] = json!(["", hhmm(i), hhmm(i + 1)]);
        root["fact"]["data"][&key]["GPV1.1"][(i + 1).to_string()] = json!("yes");
    }
    let all = |root: &serde_json::Value| {
        ScheduleCaptionBuilder::build_all_groups(root, epoch, None, "", KYIV_TZ, None)
    };
    let complete = all(&root);
    assert!(complete.confirms_no_outages());
    root["preset"]["time_zone"]["3"][2] = json!("01:20");
    assert!(!all(&root).confirms_no_outages());
    assert_ne!(
        complete.caption_meta_signature,
        all(&root).caption_meta_signature
    );
    root["preset"]["time_zone"]["3"][2] = json!("01:30");
    root["preset"]["sch_names"]["GPV2.1"] = json!("Черга 2.1");
    assert_eq!(
        all(&root),
        complete,
        "a label alone does not add a daily row"
    );
    root["fact"]["data"][&key]["GPV1.1"]["48"] = json!("no");
    let text = ScheduleCaptionBuilder::all_groups_text_fallback(&root, epoch, &all(&root).caption);
    assert!(text.contains("Район &lt;1&gt; &amp; 2"));
    assert!(text.contains("23:30-24:00"));
    assert!(!text.contains("2.1 —"), "{text}");
    assert!(!text.contains("Графік неповний"));
    root["fact"]["data"][&key]["GPV1.1"]["1"] = json!(null);
    let unreadable = all(&root);
    assert!(!unreadable.has_complete_schedule);
    assert!(unreadable.caption.contains("Не вдалося прочитати"));
    assert!(!unreadable.confirms_no_outages());
}

#[test]
fn regional_schedule_uses_published_rows_including_groups_without_outages() {
    use dtek_core::schedule::active_group_keys;
    let epoch = local_day_epoch(NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(), KYIV_TZ);
    let key = epoch.to_string();
    let clear: serde_json::Value = (1..=24)
        .map(|hour| (hour.to_string(), json!("yes")))
        .collect::<serde_json::Map<_, _>>()
        .into();
    for (source, count, names) in [("dtek-kyiv", 60, 120), ("dtek-dnipro", 18, 48)] {
        let mut root = json!({"fact":{"data":{key.clone(): {}}},"preset":{"sch_names":{}}});
        let build = |doc: &serde_json::Value| {
            ScheduleCaptionBuilder::build_all_groups(doc, epoch, None, "", KYIV_TZ, None)
        };
        for n in 1..=count {
            let group = format!("GPV{n}.1");
            root["preset"]["sch_names"][&group] = json!(format!("Група {n}.1"));
            root["fact"]["data"][&key][&group] = clear.clone();
        }
        assert!(build(&root).confirms_no_outages());
        root["fact"]["data"][&key]["GPV1.1"]["10"] = json!("no");
        let mixed = build(&root);
        assert!(mixed.has_complete_schedule && mixed.has_scheduled_outages);
        assert!(!mixed.confirms_no_outages());
        for n in 1..=count {
            root["preset"]["sch_names"][format!("GPV{n}.2")] = json!("Стара група");
        }
        if source == "dtek-dnipro" {
            for n in 1001..=1006 {
                for i in 1..=2 {
                    root["preset"]["sch_names"][format!("GPV{n}.{i}")] = json!("Стара група");
                }
            }
        }
        assert_eq!(
            root["preset"]["sch_names"].as_object().unwrap().len(),
            names
        );
        assert_eq!(
            build(&root),
            mixed,
            "extra labels must not change signatures"
        );
        let groups = active_group_keys(source, &root["fact"], &root["preset"]);
        assert_eq!(groups.len(), count);
        assert_eq!(groups.last().unwrap(), &format!("GPV{count}.1"));
        let text = ScheduleCaptionBuilder::all_groups_text_fallback(&root, epoch, &mixed.caption);
        assert!(text.contains("09:00-10:00") && text.contains("не очікується"));
        assert!(!text.contains("Стара група") && !text.contains("неповний"));
        root["fact"]["data"] = json!({});
        assert!(active_group_keys(source, &root["fact"], &root["preset"]).is_empty());
        assert!(!build(&root).confirms_no_outages());
    }
}

#[test]
fn schedule_changes_dedup_watch_and_reminders() {
    // 1. ScheduleChangeBaseline
    let prev_halves = ScheduleChangeBaseline::halves_from_summary(Some(
        "відключення: 08:00-12:00; можливі: 16:30-18:00",
    ))
    .unwrap();
    let curr_halves =
        ScheduleChangeBaseline::halves_from_summary(Some("відключення: 08:00-10:00, 16:30-18:00"))
            .unwrap();
    let diff = ScheduleChangeBaseline::compare(&prev_halves, &curr_halves, None).unwrap();
    assert_eq!(diff.changes[16], ""); // 08:00 unchanged
    assert_eq!(diff.changes[20], "removed"); // 10:00 cancelled
    assert_eq!(diff.changes[33], "changed"); // 16:30 maybe -> no

    let mut encoded_map = BTreeMap::new();
    encoded_map.insert("GPV1.1".to_string(), prev_halves.clone());
    let encoded_json = ScheduleChangeBaseline::encode(&encoded_map);
    let parsed: HashMap<String, String> = serde_json::from_str(&encoded_json).unwrap();
    assert_eq!(
        ScheduleChangeBaseline::decode(parsed.get("GPV1.1").map(String::as_str)),
        Some(prev_halves)
    );

    // 2. PublishDeduplicationHelper (UPPERCASE SHA-256)
    let op_key = PublishDeduplicationHelper::build_schedule_operation_key(
        "sub1",
        "-1001",
        "1700000000",
        "GPV1.1",
        "abc",
    );
    assert!(op_key.starts_with("schedule:"));
    assert!(op_key["schedule:".len()..]
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'A'..=b'F')));
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let msg_state =
        PublishDeduplicationHelper::mark_pending_send(None, 1700000000, op_key.clone(), now);
    assert!(PublishDeduplicationHelper::should_skip_sending(
        Some(&msg_state),
        &op_key,
        now + Duration::minutes(5),
        Duration::minutes(10)
    ));
    assert!(!PublishDeduplicationHelper::should_skip_sending(
        Some(&msg_state),
        "schedule:DIFFERENT",
        now + Duration::minutes(5),
        Duration::minutes(10)
    ));

    // 3. RegionalScheduleWatch flapping suppression
    let day = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
    let day_epoch = local_day_epoch(day, KYIV_TZ);
    let v1 = json!({
        "fact": { "update": "01.06 09:00", "data": { day_epoch.to_string(): { "GPV1.1": { "1": "yes" } } } }
    });
    let v1_same_slots = json!({
        "fact": { "update": "01.06 09:05", "data": { day_epoch.to_string(): { "GPV1.1": { "1": "yes" } } } }
    });
    let v2 = json!({
        "fact": { "update": "01.06 09:10", "data": { day_epoch.to_string(): { "GPV1.1": { "1": "no" } } } }
    });
    let mut watch = RegionalScheduleWatch::new();
    let s1 = RegionalScheduleWatch::compute_signature(&v1, KYIV_TZ, now).unwrap();
    let s1b = RegionalScheduleWatch::compute_signature(&v1_same_slots, KYIV_TZ, now).unwrap();
    let s2 = RegionalScheduleWatch::compute_signature(&v2, KYIV_TZ, now).unwrap();

    assert_eq!(
        watch.observe("kyiv", s1.clone(), now).kind,
        RegionalWatchObservationKind::Seeded
    );
    assert_eq!(
        watch.observe("kyiv", s1b, now + Duration::minutes(1)).kind,
        RegionalWatchObservationKind::Unchanged
    );
    assert_eq!(
        watch.observe("kyiv", s2, now + Duration::minutes(2)).kind,
        RegionalWatchObservationKind::Changed
    );
    // Flapping back to v1 within 15 minutes -> Reverted!
    assert_eq!(
        watch.observe("kyiv", s1, now + Duration::minutes(3)).kind,
        RegionalWatchObservationKind::Reverted
    );

    // 4. ScheduleReminderPlanner (for_group + for_house)
    let mut tz_slots = serde_json::Map::new();
    let mut hours = serde_json::Map::new();
    for h in 0..24 {
        let key = (h + 1).to_string();
        let start = format!("{h:02}:00");
        let end = format!("{:02}:00", h + 1);
        tz_slots.insert(key.clone(), json!([format!("{start}-{end}"), start, end]));
        hours.insert(key, json!(if h == 14 || h == 15 { "no" } else { "yes" }));
    }
    let remind_now = local_to_utc_lenient(day.and_hms_opt(13, 45, 0).unwrap(), KYIV_TZ);
    let mut sub = ChannelSubscriptionState {
        region_id: "kyiv".to_string(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: Some("GPV1.1".to_string()),
        enabled: true,
        ..Default::default()
    };
    sub.set_reminder_minutes(15);

    let region_sched = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".to_string(),
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(remind_now - Duration::minutes(1))),
        fact: json!({ "data": { day_epoch.to_string(): { "GPV1.1": hours } } }),
        preset: json!({ "time_zone": tz_slots }),
        ..Default::default()
    };
    let reminders = ScheduleReminderPlanner::for_group(&sub, &region_sched, KYIV_TZ, remind_now);
    assert_eq!(reminders.len(), 1);
    assert_eq!(
        reminders[0].start_utc,
        local_to_utc_lenient(day.and_hms_opt(14, 0, 0).unwrap(), KYIV_TZ)
    );
    assert_eq!(reminders[0].due_at_utc(), remind_now);

    let house = DtekDataApiSubscription {
        source_id: "dtek-kyiv".to_string(),
        settlement: "".to_string(),
        street: "Хрещатик".to_string(),
        building: "1".to_string(),
        enabled: true,
        monitoring_active: true,
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(remind_now - Duration::minutes(1))),
        data_status: Some(DtekDataApiDataStatus {
            status: "current".to_string(),
            ..Default::default()
        }),
        state: Some(json!({
            "address_available": true,
            "schedule_applicable": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "Хрещатик",
                "building": "1"
            },
            "schedule_status": { "availability": "available" },
            "lines": [{
                "id": "line-1",
                "group": "GPV1.1",
                "schedule": {
                    "context_only": false,
                    "time_zone": tz_slots,
                    "days": {
                        day_epoch.to_string(): { "hours": hours }
                    }
                }
            }]
        })),
        ..Default::default()
    };
    let house_reminders = ScheduleReminderPlanner::for_house(&sub, &house, KYIV_TZ, remind_now);
    assert_eq!(house_reminders, reminders);
}

#[test]
fn active_scheduled_outage_uses_verified_half_open_ranges() {
    let date = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
    let day = local_day_epoch(date, KYIV_TZ);
    let at = |h, m| local_to_utc_lenient(date.and_hms_opt(h, m, 0).unwrap(), KYIV_TZ);
    let end = |summary: &str, now| {
        ScheduleNotificationTimeHelper::active_outage_end(summary, day, now, KYIV_TZ)
    };
    let summary = "відключення: 08:00-09:30, 23:00-24:00";
    assert_eq!(end(summary, at(7, 59)), None);
    assert_eq!(end(summary, at(8, 0)), Some(at(9, 30)));
    assert_eq!(end(summary, at(9, 30)), None);
    let midnight = local_to_utc_lenient(
        date.succ_opt().unwrap().and_hms_opt(0, 0, 0).unwrap(),
        KYIV_TZ,
    );
    assert_eq!(end(summary, at(23, 59)), Some(midnight));
    assert_eq!(end(summary, midnight), None);
    for input in [
        "можливі: 08:00-09:30",
        "неповний графік; відключення: 08:00-09:30",
        "довідковий графік, чергу не підтверджено; відключення: 08:00-09:30",
        "відключення: 08:00-09:30, 10:00-25:00",
        "відключення: 08:00-09:30, 09:00-11:00",
    ] {
        assert_eq!(end(input, at(8, 30)), None, "{input}");
    }
}

#[test]
fn notification_time_helper_and_ukrainian_fuzzy_text() {
    let day = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
    let day_epoch = local_day_epoch(day, KYIV_TZ);
    let now = local_to_utc_lenient(day.and_hms_opt(10, 30, 0).unwrap(), KYIV_TZ);

    let relevant = ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
        Some("відключення: 08:00-09:00, 10:00-12:00, 14:00-16:00"),
        day_epoch,
        now,
        KYIV_TZ,
    );
    assert_eq!(relevant, "відключення: 10:30-12:00, 14:00-16:00");

    let snaps = vec![ScheduleChangeTimeSnapshot {
        day_epoch,
        current_schedule_slots_summary: Some("відключення: 09:00-10:00, 14:00-16:00".to_string()),
    }];
    let nearest =
        ScheduleNotificationTimeHelper::build_nearest_outage_candidates(&snaps, now, KYIV_TZ, 5);
    assert_eq!(nearest, vec!["сьогодні 14:00"]);

    // Ukrainian apostrophe & fuzzy matching
    assert_eq!(normalize_search_text("вул. Кам’янська"), "ВУЛ КАМЯНСЬКА");
    assert_eq!(normalize_search_text("вул. Камʼянська"), "ВУЛ КАМЯНСЬКА");
    assert_eq!(normalize_search_text("вул. Кам'янська"), "ВУЛ КАМЯНСЬКА");
    assert_eq!(normalize_compact_search_text("вул. 10-А / 2"), "ВУЛ10А2");
    assert_eq!(compute_levenshtein_distance("Хрещатик", "Хрещатік"), 1);

    let catalog = [
        "вул. Хрещатик",
        "вул. Шевченка",
        "просп. Перемоги",
        "вул. Кам’янська",
    ];
    assert_eq!(
        suggest_values(catalog, "Камянська", 5),
        vec!["вул. Кам’янська"]
    );
    assert_eq!(
        suggest_values(catalog, "Хрещатик", 5),
        vec!["вул. Хрещатик"]
    );
    assert_eq!(
        suggest_values(catalog, "вул. Хрещатік", 5),
        vec!["вул. Хрещатик"]
    );
    assert_eq!(
        suggest_values_prefer_contains(catalog, "Шевчен", 5),
        vec!["вул. Шевченка"]
    );

    // HourState & SetupStep round-trips
    assert_eq!(
        HourState::from_halves(HalfHourState::No, HalfHourState::Yes),
        HourState::First
    );
    assert_eq!(
        HourState::MSecond.to_halves(),
        (HalfHourState::Yes, HalfHourState::Maybe)
    );
    let step_json = serde_json::to_string(&SetupStep::AwaitHouse).unwrap();
    assert_eq!(step_json, "4");
    assert_eq!(
        serde_json::from_str::<SetupStep>("4").unwrap(),
        SetupStep::AwaitHouse
    );
    assert_eq!(
        serde_json::from_str::<SetupStep>("\"AwaitHouse\"").unwrap(),
        SetupStep::AwaitHouse
    );
    let _ = DayMessageState::default();
}

#[test]
fn schedule_reminder_planner_edge_cases() {
    let build_tz_slots = || {
        let mut tz_slots = serde_json::Map::new();
        for h in 0..24 {
            let key = (h + 1).to_string();
            let start = format!("{h:02}:00");
            let end = format!("{:02}:00", h + 1);
            tz_slots.insert(key, json!([format!("{start}-{end}"), start, end]));
        }
        tz_slots
    };

    let build_hours = |f: &dyn Fn(usize) -> &'static str| {
        let mut hours = serde_json::Map::new();
        for h in 0..24 {
            hours.insert((h + 1).to_string(), json!(f(h)));
        }
        hours
    };

    let mut sub = ChannelSubscriptionState {
        region_id: "kyiv".to_string(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: Some("GPV1.1".to_string()),
        enabled: true,
        ..Default::default()
    };
    sub.set_reminder_minutes(15);
    let tz_slots = build_tz_slots();

    // 1. Possible-only slots (maybe/mfirst/msecond) produce ZERO reminders.
    let day1 = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
    let epoch1 = local_day_epoch(day1, KYIV_TZ);
    let now_possible = local_to_utc_lenient(day1.and_hms_opt(9, 45, 0).unwrap(), KYIV_TZ);
    let possible_hours = build_hours(&|h| match h {
        10 => "maybe",
        11 => "mfirst",
        12 => "msecond",
        _ => "yes",
    });
    let possible_region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".to_string(),
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(now_possible - Duration::minutes(1))),
        fact: json!({ "data": { epoch1.to_string(): { "GPV1.1": possible_hours } } }),
        preset: json!({ "time_zone": tz_slots }),
        ..Default::default()
    };
    assert!(
        ScheduleReminderPlanner::for_group(&sub, &possible_region, KYIV_TZ, now_possible)
            .is_empty()
    );

    // 2. Midnight-crossing contiguous outage (23:00-24:00 day1 + 00:00-02:00 day2) -> single occurrence!
    let day2 = NaiveDate::from_ymd_opt(2026, 6, 2).unwrap();
    let epoch2 = local_day_epoch(day2, KYIV_TZ);
    let now_midnight = local_to_utc_lenient(day1.and_hms_opt(22, 45, 0).unwrap(), KYIV_TZ);
    let day1_hours = build_hours(&|h| if h == 23 { "no" } else { "yes" });
    let day2_hours = build_hours(&|h| if h < 2 { "no" } else { "yes" });
    let cross_region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".to_string(),
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(now_midnight - Duration::minutes(1))),
        fact: json!({
            "data": {
                epoch1.to_string(): { "GPV1.1": day1_hours },
                epoch2.to_string(): { "GPV1.1": day2_hours }
            }
        }),
        preset: json!({ "time_zone": tz_slots }),
        ..Default::default()
    };
    let cross_reminders =
        ScheduleReminderPlanner::for_group(&sub, &cross_region, KYIV_TZ, now_midnight);
    assert_eq!(cross_reminders.len(), 1);
    assert_eq!(
        cross_reminders[0].start_utc,
        local_to_utc_lenient(day1.and_hms_opt(23, 0, 0).unwrap(), KYIV_TZ)
    );
    assert_eq!(
        cross_reminders[0].end_utc,
        local_to_utc_lenient(day2.and_hms_opt(2, 0, 0).unwrap(), KYIV_TZ)
    );

    // 3. Stale house / unconfirmed line / non-current status rejected.
    let valid_house = DtekDataApiSubscription {
        source_id: "dtek-kyiv".to_string(),
        settlement: "".to_string(),
        street: "Хрещатик".to_string(),
        building: "1".to_string(),
        enabled: true,
        monitoring_active: true,
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(now_midnight - Duration::minutes(1))),
        data_status: Some(DtekDataApiDataStatus {
            status: "current".to_string(),
            ..Default::default()
        }),
        state: Some(json!({
            "address_available": true,
            "schedule_applicable": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "Хрещатик",
                "building": "1"
            },
            "schedule_status": { "availability": "available" },
            "lines": [{
                "id": "line-1",
                "group": "GPV1.1",
                "schedule": {
                    "context_only": false,
                    "time_zone": tz_slots,
                    "days": {
                        epoch1.to_string(): { "hours": day1_hours },
                        epoch2.to_string(): { "hours": day2_hours }
                    }
                }
            }]
        })),
        ..Default::default()
    };
    assert_eq!(
        ScheduleReminderPlanner::for_house(&sub, &valid_house, KYIV_TZ, now_midnight).len(),
        1
    );

    // A midnight end is valid for 23:00 only. A malformed midday slot invalidates
    // the entire grid, even if the planned outage is later in the evening.
    for (key, start) in [("24", "23:00"), ("12", "11:00")] {
        let mut region = cross_region.clone();
        let mut house = valid_house.clone();
        let slot = json!([format!("{start}-00:00"), start, "00:00"]);
        region.preset["time_zone"][key] = slot.clone();
        house.state.as_mut().unwrap()["lines"][0]["schedule"]["time_zone"][key] = slot;
        let expected = if key == "24" {
            cross_reminders.as_slice()
        } else {
            &[]
        };
        assert_eq!(
            ScheduleReminderPlanner::for_group(&sub, &region, KYIV_TZ, now_midnight),
            expected
        );
        assert_eq!(
            ScheduleReminderPlanner::for_house(&sub, &house, KYIV_TZ, now_midnight),
            expected
        );
    }

    let mut stale_house = valid_house.clone();
    stale_house.is_stale = true;
    assert!(
        ScheduleReminderPlanner::for_house(&sub, &stale_house, KYIV_TZ, now_midnight).is_empty()
    );

    let mut degraded_house = valid_house.clone();
    degraded_house.data_status = Some(DtekDataApiDataStatus {
        status: "stale".to_string(),
        ..Default::default()
    });
    assert!(
        ScheduleReminderPlanner::for_house(&sub, &degraded_house, KYIV_TZ, now_midnight).is_empty()
    );

    let mut unconfirmed_sub = sub.clone();
    unconfirmed_sub.line_selection_needs_confirmation = true;
    assert!(ScheduleReminderPlanner::for_house(
        &unconfirmed_sub,
        &valid_house,
        KYIV_TZ,
        now_midnight
    )
    .is_empty());

    // 4. DST spring gap (2026-03-29 03:30 -> 01:30Z) and autumn overlap (2026-10-25 03:30 -> 00:30Z).
    let spring_day = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
    let spring_epoch = local_day_epoch(spring_day, KYIV_TZ);
    let spring_now = Utc.with_ymd_and_hms(2026, 3, 29, 1, 15, 0).unwrap();
    let spring_hours = build_hours(&|h| match h {
        3 => "second", // 03:30-04:00 (gap)
        4 => "no",     // 04:00-05:00
        _ => "yes",
    });
    let spring_region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".to_string(),
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(spring_now - Duration::minutes(1))),
        fact: json!({ "data": { spring_epoch.to_string(): { "GPV1.1": spring_hours } } }),
        preset: json!({ "time_zone": tz_slots }),
        ..Default::default()
    };
    let spring_res = ScheduleReminderPlanner::for_group(&sub, &spring_region, KYIV_TZ, spring_now);
    assert_eq!(spring_res.len(), 1);
    assert_eq!(
        spring_res[0].start_utc,
        Utc.with_ymd_and_hms(2026, 3, 29, 1, 30, 0).unwrap()
    );

    let autumn_day = NaiveDate::from_ymd_opt(2026, 10, 25).unwrap();
    let autumn_epoch = local_day_epoch(autumn_day, KYIV_TZ);
    let autumn_now = Utc.with_ymd_and_hms(2026, 10, 25, 0, 15, 0).unwrap();
    let autumn_hours = build_hours(&|h| match h {
        3 => "second", // 03:30-04:00 (ambiguous overlap -> earlier instant 00:30Z)
        4 => "no",     // 04:00-05:00
        _ => "yes",
    });
    let autumn_region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".to_string(),
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(autumn_now - Duration::minutes(1))),
        fact: json!({ "data": { autumn_epoch.to_string(): { "GPV1.1": autumn_hours } } }),
        preset: json!({ "time_zone": tz_slots }),
        ..Default::default()
    };
    let autumn_res = ScheduleReminderPlanner::for_group(&sub, &autumn_region, KYIV_TZ, autumn_now);
    assert_eq!(autumn_res.len(), 1);
    assert_eq!(
        autumn_res[0].start_utc,
        Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap()
    );
}

#[test]
fn regional_schedule_watch_past_days_slots_and_ttl_expiry() {
    let yesterday = NaiveDate::from_ymd_opt(2026, 5, 31).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
    let tomorrow = NaiveDate::from_ymd_opt(2026, 6, 2).unwrap();
    let y_epoch = local_day_epoch(yesterday, KYIV_TZ);
    let t_epoch = local_day_epoch(today, KYIV_TZ);
    let tm_epoch = local_day_epoch(tomorrow, KYIV_TZ);
    let now = local_to_utc_lenient(today.and_hms_opt(10, 0, 0).unwrap(), KYIV_TZ);

    let payload_v1 = json!({
        "fact": {
            "update": "01.06.2026 09:00",
            "data": {
                y_epoch.to_string(): { "GPV1.1": { "1": "no" } },
                t_epoch.to_string(): { "GPV1.1": { "1": "yes" } },
                tm_epoch.to_string(): { "GPV1.1": { "1": "no" } }
            }
        },
        "preset": {
            "updateFact": "01.06.2026 09:00",
            "time_zone": { "1": ["00-01", "00:00", "01:00"], "2": ["01-02", "01:00", "02:00"] }
        }
    });
    let payload_v1_new_stamp = json!({
        "fact": {
            "update": "01.06.2026 09:59",
            "data": {
                y_epoch.to_string(): { "GPV1.1": { "1": "yes" } }, // past day mutated -> ignored!
                t_epoch.to_string(): { "GPV1.1": { "1": "yes" } },
                tm_epoch.to_string(): { "GPV1.1": { "1": "no" } }
            }
        },
        "preset": {
            "updateFact": "01.06.2026 09:59",
            "time_zone": { "2": ["01-02", "01:00", "02:00"], "1": ["00-01", "00:00", "01:00"] }
        }
    });
    let payload_slots_changed = json!({
        "fact": {
            "update": "01.06.2026 10:05",
            "data": {
                t_epoch.to_string(): { "GPV1.1": { "1": "yes" } },
                tm_epoch.to_string(): { "GPV1.1": { "1": "no" } }
            }
        },
        "preset": {
            "time_zone": { "1": ["00-01", "00:00", "01:00"], "2": ["01-02", "01:00", "02:00"], "3": ["02-03", "02:00", "03:00"] }
        }
    });
    let payload_v2 = json!({
        "fact": {
            "update": "01.06.2026 10:10",
            "data": {
                t_epoch.to_string(): { "GPV1.1": { "1": "no" } },
                tm_epoch.to_string(): { "GPV1.1": { "1": "no" } }
            }
        },
        "preset": {
            "time_zone": { "1": ["00-01", "00:00", "01:00"], "2": ["01-02", "01:00", "02:00"] }
        }
    });

    let sig1 = RegionalScheduleWatch::compute_signature(&payload_v1, KYIV_TZ, now).unwrap();
    // Past day excluded from day_hashes!
    assert!(!sig1.day_hashes.contains_key(&y_epoch));
    assert!(sig1.day_hashes.contains_key(&t_epoch));
    assert!(sig1.day_hashes.contains_key(&tm_epoch));
    assert_eq!(sig1.slots_key, "1,2");

    let sig1_stamp =
        RegionalScheduleWatch::compute_signature(&payload_v1_new_stamp, KYIV_TZ, now).unwrap();
    assert_eq!(sig1.fingerprint, sig1_stamp.fingerprint);

    let sig_slots =
        RegionalScheduleWatch::compute_signature(&payload_slots_changed, KYIV_TZ, now).unwrap();
    assert_eq!(sig_slots.slots_key, "1,2,3");

    let sig2 = RegionalScheduleWatch::compute_signature(&payload_v2, KYIV_TZ, now).unwrap();

    let mut watch = RegionalScheduleWatch::new();
    assert_eq!(
        watch.observe("mykolaiv_obl", sig1.clone(), now).kind,
        RegionalWatchObservationKind::Seeded
    );
    assert_eq!(
        watch
            .observe("mykolaiv_obl", sig1_stamp, now + Duration::minutes(1))
            .kind,
        RegionalWatchObservationKind::Unchanged
    );
    // Slot layout change is always Changed, never Reverted.
    let slots_obs = watch.observe("mykolaiv_obl", sig_slots, now + Duration::minutes(2));
    assert_eq!(slots_obs.kind, RegionalWatchObservationKind::Changed);
    assert!(slots_obs.slots_changed);

    // Move to v2, wait > 15 min TTL, then returning to sig1 is Changed (TTL expired!).
    watch.forget("mykolaiv_obl");
    assert_eq!(
        watch.observe("mykolaiv_obl", sig1.clone(), now).kind,
        RegionalWatchObservationKind::Seeded
    );
    assert_eq!(
        watch
            .observe("mykolaiv_obl", sig2, now + Duration::minutes(1))
            .kind,
        RegionalWatchObservationKind::Changed
    );
    assert_eq!(
        watch
            .observe("mykolaiv_obl", sig1, now + Duration::minutes(20))
            .kind,
        RegionalWatchObservationKind::Changed
    );
}

#[test]
fn debug_formatting_redacts_all_secrets() {
    let dir = TempDir::new().unwrap();
    let mut env = HashMap::new();
    env.insert(
        "TelegramChannelOutageBot__BotToken".to_string(),
        "SECRET_BOT_TOKEN_999".to_string(),
    );
    env.insert(
        "TelegramChannelOutageBot__OpenAiApiKey".to_string(),
        "SECRET_OPENAI_KEY_999".to_string(),
    );
    env.insert(
        "TelegramChannelOutageBot__PowerMcpToken".to_string(),
        "SECRET_MCP_TOKEN_999".to_string(),
    );
    env.insert(
        "DtekDataApi__ServiceToken".to_string(),
        "SECRET_DATA_API_TOKEN_999".to_string(),
    );

    let worker = load_worker_config(dir.path(), &env).unwrap();
    let worker_dbg = format!("{worker:?}");
    for secret in [
        "SECRET_BOT_TOKEN_999",
        "SECRET_OPENAI_KEY_999",
        "SECRET_MCP_TOKEN_999",
        "SECRET_DATA_API_TOKEN_999",
    ] {
        assert!(
            !worker_dbg.contains(secret),
            "Debug output leaked secret '{secret}': {worker_dbg}"
        );
    }

    let mut web_env = HashMap::new();
    web_env.insert(
        "ASPNETCORE_ENVIRONMENT".to_string(),
        "Development".to_string(),
    );
    web_env.insert(
        "TelegramAddressWebApp__DataApiServiceToken".to_string(),
        "SECRET_WEB_DATA_API_999".to_string(),
    );
    web_env.insert(
        "TelegramWebAppAuth__BotToken".to_string(),
        "SECRET_WEB_BOT_999".to_string(),
    );
    web_env.insert(
        "TelegramWebAppAuth__InitDataSecret".to_string(),
        "SECRET_INIT_DATA_999".to_string(),
    );
    web_env.insert(
        "TelegramWebAppAuth__LaunchSigningKey".to_string(),
        "SECRET_LAUNCH_KEY_999".to_string(),
    );
    web_env.insert(
        "TemplateAssistant__ApiKey".to_string(),
        "SECRET_TEMPLATE_KEY_999".to_string(),
    );

    let webapp = load_webapp_config(dir.path(), &web_env).unwrap();
    let webapp_dbg = format!("{webapp:?}");
    for secret in [
        "SECRET_WEB_DATA_API_999",
        "SECRET_WEB_BOT_999",
        "SECRET_INIT_DATA_999",
        "SECRET_LAUNCH_KEY_999",
        "SECRET_TEMPLATE_KEY_999",
    ] {
        assert!(
            !webapp_dbg.contains(secret),
            "WebApp Debug output leaked secret '{secret}': {webapp_dbg}"
        );
    }

    let init_cfg = InitDataValidationConfig {
        init_data_secret: [0xAB; 32],
        max_age_seconds: 3600,
        future_skew_seconds: 30,
    };
    let init_dbg = format!("{init_cfg:?}");
    assert!(init_dbg.contains("[REDACTED]"));
    assert!(!init_dbg.contains("171"));
}

#[test]
fn schedule_nmfirst_nmsecond_parity_and_sample_preview_local_epoch() {
    let day = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
    let day_epoch = local_day_epoch(day, KYIV_TZ);
    let mut tz_slots = serde_json::Map::new();
    for h in 0..24 {
        tz_slots.insert(
            (h + 1).to_string(),
            json!([
                format!("{h:02}-{:02}", h + 1),
                format!("{h:02}:00"),
                format!("{:02}:00", h + 1)
            ]),
        );
    }
    let mut hours = serde_json::Map::new();
    for h in 0..24 {
        let token = match h {
            9 => "nmfirst",  // 09:00-09:30 mandatory, 09:30-10:00 probable
            10 => "nmsecond", // 10:00-10:30 probable, 10:30-11:00 mandatory
            _ => "yes",
        };
        hours.insert((h + 1).to_string(), json!(token));
    }
    let root = json!({
        "fact": {
            "update": "01.06.2026 08:00",
            "data": {
                day_epoch.to_string(): {
                    "GPV1.1": hours
                }
            }
        },
        "preset": {
            "time_zone": tz_slots
        }
    });

    // 1. Half-hour cells: slots 18..22 (09:00..11:00) must be '1','2','2','1'
    let cells = ScheduleCaptionBuilder::build_half_hour_cells(&root, "GPV1.1", day_epoch);
    assert_eq!(&cells[18..22], "1221");

    // 2. Caption builder splits mandatory & probable chunks and any_group_has_outages_for_day is true
    assert!(ScheduleCaptionBuilder::any_group_has_outages_for_day(&root, day_epoch));
    let built = ScheduleCaptionBuilder::build(
        &root,
        "GPV1.1",
        day_epoch,
        Some("На сьогодні"),
        "вул. Прикладна, 1",
        Some("Група 1.1"),
        None,
        KYIV_TZ,
        None,
    );
    assert!(built.has_scheduled_outages);
    assert!(built.caption.contains("09:00-09:30"));
    assert!(built.caption.contains("10:30-11:00"));
    assert!(built.caption.contains("09:30-10:30"));

    // 3. HalfHourState & half-hour ScheduleChangeBaseline::read_day_halves
    assert_eq!(HalfHourState::from_str_token("nmfirst"), HalfHourState::No);
    assert_eq!(HalfHourState::from_str_token("nmsecond"), HalfHourState::No);
    let half_preset = json!({
        "fact": {
            "data": {
                day_epoch.to_string(): {
                    "GPV1.1": { "a": "NMFirst", "b": "NMSecond" }
                }
            }
        },
        "preset": {
            "time_zone": {
                "a": ["00:00-00:30", "00:00"],
                "b": ["00:30-01:00", "00:30"]
            }
        }
    });
    let halves = ScheduleChangeBaseline::read_day_halves(&half_preset, day_epoch, Some("GPV1.1"));
    assert_eq!(halves["GPV1.1"][0], "no");
    assert_eq!(halves["GPV1.1"][1], "no");

    // 4. Reminder planner accepts nmfirst/nmsecond days without invalidating the day:
    //    nmfirst (09:00-09:30) transitions yes -> no (scheduled), while nmsecond (10:30-11:00)
    //    transitions maybe -> no (intentionally skipped by yes -> no rule).
    let mut sub = ChannelSubscriptionState {
        subscription_id: "sub-nm".to_string(),
        region_id: "kyiv".to_string(),
        street: "Хрещатик".to_string(),
        house: "1".to_string(),
        group_key: Some("GPV1.1".to_string()),
        enabled: true,
        ..Default::default()
    };
    sub.set_reminder_minutes(15);
    let now_utc = local_to_utc_lenient(day.and_hms_opt(8, 45, 0).unwrap(), KYIV_TZ);
    let region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".to_string(),
        is_stale: false,
        last_checked_at: Some(format_iso8601_o(now_utc - Duration::minutes(1))),
        fact: root["fact"].clone(),
        preset: root["preset"].clone(),
        ..Default::default()
    };
    let reminders = ScheduleReminderPlanner::for_group(&sub, &region, KYIV_TZ, now_utc);
    assert_eq!(reminders.len(), 1);
    assert_eq!(
        reminders[0].start_utc,
        local_to_utc_lenient(day.and_hms_opt(9, 0, 0).unwrap(), KYIV_TZ)
    );
    assert_eq!(
        reminders[0].end_utc,
        local_to_utc_lenient(day.and_hms_opt(9, 30, 0).unwrap(), KYIV_TZ)
    );

    // 5. build_sample_preview uses local_day_epoch(date, tz) so negative-offset TZ date matches updated_str
    let ny_tz = chrono_tz::America::New_York;
    let preview_now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap(); // 2026-06-01 08:00 EDT
    let preview = ScheduleCaptionBuilder::build_sample_preview(&sub, ny_tz, preview_now);
    assert!(!preview.contains("неповний"));
    let mut regional = sub.clone();
    regional.is_all_groups_subscription = true;
    assert!(
        !ScheduleCaptionBuilder::build_sample_preview(&regional, ny_tz, preview_now)
            .contains("Не вдалося прочитати")
    );
    assert!(
        preview.contains("01.06.2026"),
        "preview date drifted: {preview}"
    );
    assert!(
        !preview.contains("31.05.2026"),
        "preview used UTC midnight: {preview}"
    );
}

#[test]
fn config_empty_array_override_null_reset_and_empty_aspnetcore_env_fallback() {
    let mut node = ConfigNode::new();
    node.merge_json_str(
        r#"{
            "AllowedIds": [100, 200],
            "Tags": ["alpha", "beta"],
            "OptTags": ["one"],
            "NullThenEnv": null
        }"#,
        "base.json",
    )
    .unwrap();
    node.merge_json_str(
        r#"{
            "AllowedIds": [],
            "Tags": [],
            "OptTags": []
        }"#,
        "overlay.json",
    )
    .unwrap();
    node.merge_env([("NullThenEnv__0", "recovered")]);

    let mut ids = vec![999];
    node.bind_i64_list("AllowedIds", &mut ids).unwrap();
    assert!(ids.is_empty());

    let mut tags = vec!["keep?".to_string()];
    node.bind_string_list("Tags", &mut tags);
    assert!(tags.is_empty());

    let mut opt_tags = Some(vec!["stale".to_string()]);
    node.bind_opt_string_list("OptTags", &mut opt_tags);
    assert_eq!(opt_tags, Some(Vec::new()));

    let mut recovered = None;
    node.bind_opt_string_list("NullThenEnv", &mut recovered);
    assert_eq!(recovered, Some(vec!["recovered".to_string()]));

    // Empty ASPNETCORE_ENVIRONMENT falls back to DOTNET_ENVIRONMENT=Development
    let dir = TempDir::new().unwrap();
    let mut env = HashMap::new();
    env.insert("ASPNETCORE_ENVIRONMENT".to_string(), "   ".to_string());
    env.insert("DOTNET_ENVIRONMENT".to_string(), "Development".to_string());
    let loaded = load_webapp_config(dir.path(), &env).unwrap();
    assert_eq!(loaded.environment, AppEnvironment::Development);
}
