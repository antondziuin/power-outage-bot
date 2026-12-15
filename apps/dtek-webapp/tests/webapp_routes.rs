#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, EXPIRES, PRAGMA,
    RETRY_AFTER,
};
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Duration, TimeZone, Utc};
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::Sha256;
use tempfile::TempDir;
use tower::ServiceExt;

use dtek_core::auth::TelegramWebAppLaunchToken;
use dtek_core::config::{load_webapp_config, TelegramWebAppAuthOptions};
use dtek_core::models::{
    BotPersistentState, ChannelSubscriptionState, PostAppearanceSettings,
    ResolvedAddressScheduleEntry,
};
use dtek_storage::{
    BotStateSqliteStore, PostSettingsStore, ResolvedAddressScheduleReadStore,
    ResolvedAddressScheduleSqliteStore, SubscriptionPostSettingsInfo,
    TelegramWebAppSubscriptionOwnerStore, TemplateAssistantSessionStore, TemplateEditorGrantStore,
};
use dtek_webapp::adapters::CoreAuthTokenVerifier;
use dtek_webapp::backend::{
    AddressCatalogBackend, AddressGroupResolution, AddressLineDto, AssistantError,
    AssistantReplyDto, AssistantStatusDto, AssistantUsageDto, CatalogError, ImageRenderError,
    ScheduleImageBackend, ScheduleTemplatePreviewItem, TemplateAssistantBackend,
    TemplateCatalogBackend,
};
use dtek_webapp::clock::Clock;
use dtek_webapp::draft_store::TemplateEditorDraftStore;
use dtek_webapp::rate_limit::{RateLimitConfig, WebAppRateLimiter};
use dtek_webapp::region_groups::RegionGroupCatalog;
use dtek_webapp::routes::build_router;
use dtek_webapp::state::{WebAppRuntimeConfig, WebAppState};

const TEST_BOT_TOKEN: &str = "123456:TEST_BOT_TOKEN_FOR_WEBAPP_INTEGRATION_TESTS";
const VALID_HTML: &str =
    "<!doctype html><html><head></head><body><main>{{schedule}}</main></body></html>";

struct TestClock(DateTime<Utc>);

impl Clock for TestClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
}

struct FakeCatalog {
    house_error: Option<CatalogError>,
}

#[async_trait]
impl AddressCatalogBackend for FakeCatalog {
    async fn fetch_city_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
    ) -> Result<Vec<String>, CatalogError> {
        Ok(vec!["м. Бровари".into(), "м. Ірпінь".into()])
    }

    async fn fetch_street_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
        _include_city: bool,
        city: &str,
    ) -> Result<Vec<String>, CatalogError> {
        if city == "с. Безвуличне" {
            Ok(vec![String::new(), "вул. Шевченка".into()])
        } else {
            Ok(vec!["вул. Хрещатик".into(), "вул. Соборна".into()])
        }
    }

    async fn fetch_house_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
        _include_city: bool,
        _city: &str,
        _street: &str,
    ) -> Result<Vec<String>, CatalogError> {
        if let Some(err) = &self.house_error {
            return Err(err.clone());
        }
        Ok(vec!["1".into(), "1-А".into(), "2".into(), "10".into()])
    }

    async fn resolve_address_group(
        &self,
        _region_id: &str,
        _source_url: &str,
        _include_city: bool,
        _city: &str,
        _street: &str,
        _house: &str,
    ) -> Result<AddressGroupResolution, CatalogError> {
        Ok(AddressGroupResolution {
            resolved: true,
            group_key: "GPV1.2".into(),
            group_label: "1.2".into(),
            lines: vec![AddressLineDto {
                id: "line-1".into(),
                label: "Лінія 1".into(),
                group_key: "GPV1.2".into(),
                group_label: "1.2".into(),
            }],
            error: String::new(),
        })
    }

    async fn fetch_group_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
    ) -> Result<Vec<String>, CatalogError> {
        Ok(vec![
            "GPV1.10".into(),
            "GPV1.2".into(),
            "GPV2.1".into(),
            "GPV1.1".into(),
        ])
    }
}

struct FakeRenderer {
    mode: RenderMode,
}

#[derive(Clone, Copy)]
enum RenderMode {
    Ok,
    Busy,
    Failed,
}

#[async_trait]
impl ScheduleImageBackend for FakeRenderer {
    async fn render_day_png(
        &self,
        _normalized_schedule_json: &str,
        _group_key: &str,
        _day_epoch: i64,
        _day_selector: &str,
        _address_label: &str,
    ) -> Result<Vec<u8>, ImageRenderError> {
        match self.mode {
            RenderMode::Ok => Ok(vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            RenderMode::Busy => Err(ImageRenderError::Busy),
            RenderMode::Failed => Err(ImageRenderError::Failed("chromium crashed".into())),
        }
    }
}

struct FakeTemplates;

#[async_trait]
impl TemplateCatalogBackend for FakeTemplates {
    fn default_css(&self) -> &str {
        ":where(body){font-family:Arial,sans-serif}"
    }

    fn normalize_template_id(&self, raw: Option<&str>) -> String {
        match raw.map(str::trim).unwrap_or("standard") {
            "dark" => "dark".into(),
            "custom" => "custom".into(),
            "numeric" => "numeric".into(),
            _ => "standard".into(),
        }
    }

    fn validate_and_normalize_html(&self, html: &str) -> Result<String, String> {
        if html.contains("{{schedule}}") && !html.contains("<script") {
            Ok(html.trim().to_string())
        } else {
            Err("HTML має містити {{schedule}} без скриптів.".into())
        }
    }

    async fn build_preview_catalog(
        &self,
        _info: &SubscriptionPostSettingsInfo,
    ) -> Vec<ScheduleTemplatePreviewItem> {
        vec![
            ScheduleTemplatePreviewItem {
                id: "standard".into(),
                label: "Стандартний".into(),
                description: "Базовий".into(),
                html: VALID_HTML.into(),
                preview_html: Some("<!doctype html><html></html>".into()),
                preview_width: Some(860),
                preview_height: Some(1000),
            },
            ScheduleTemplatePreviewItem {
                id: "dark".into(),
                label: "Темний".into(),
                description: "Темна тема".into(),
                html: VALID_HTML.replace("<head>", "<head><style>body{color:#fff}</style>"),
                preview_html: None,
                preview_width: None,
                preview_height: None,
            },
        ]
    }

    fn is_retired(&self, preset_id: &str, info: &SubscriptionPostSettingsInfo) -> bool {
        preset_id == "numeric" && info.settings.image_template_id != "numeric"
    }

    fn unsuitable_for(
        &self,
        _catalog: &[ScheduleTemplatePreviewItem],
        _info: &SubscriptionPostSettingsInfo,
        _group_count: Option<usize>,
    ) -> Vec<String> {
        Vec::new()
    }
}

struct FakeAssistant {
    quota_exceeded: bool,
    now: DateTime<Utc>,
}

#[async_trait]
impl TemplateAssistantBackend for FakeAssistant {
    async fn status(&self, user_id: Option<i64>) -> Result<AssistantStatusDto, AssistantError> {
        let resets_at = self.now + Duration::hours(12);
        Ok(AssistantStatusDto {
            enabled: true,
            authenticated: user_id.is_some(),
            daily_limit: 100_000,
            used_tokens: if user_id.is_some() { 500 } else { 0 },
            remaining_tokens: if user_id.is_some() { 99_500 } else { 0 },
            resets_at,
        })
    }

    async fn generate(
        &self,
        _user_id: i64,
        prompt: &str,
        html: &str,
        _scope: &str,
    ) -> Result<AssistantReplyDto, AssistantError> {
        let usage = AssistantUsageDto {
            daily_limit: 100_000,
            used_tokens: if self.quota_exceeded { 100_000 } else { 1200 },
            remaining_tokens: if self.quota_exceeded { 0 } else { 98_800 },
            resets_at: self.now + Duration::hours(6),
        };
        if self.quota_exceeded {
            return Err(AssistantError::Api {
                status_code: 429,
                code: "daily_limit_exceeded".into(),
                message: "Денний ліміт токенів вичерпано.".into(),
                usage: Some(usage),
            });
        }
        Ok(AssistantReplyDto {
            message: format!("Оновлено за запитом: {prompt}"),
            html: html.to_string(),
            usage,
            input_tokens: 400,
            output_tokens: 300,
            total_tokens: 700,
        })
    }
}

fn sign_init_data(bot_token: &str, user_id: i64, auth_date: i64) -> anyhow::Result<String> {
    let secret = TelegramWebAppLaunchToken::derive_init_data_secret(bot_token)?;
    let user_json = format!(r#"{{"id":{user_id},"first_name":"Tester"}}"#);
    let check_string = format!("auth_date={auth_date}\nquery_id=AAHdF6IQ\nuser={user_json}");
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret)?;
    mac.update(check_string.as_bytes());
    let hash = hex::encode(mac.finalize().into_bytes());
    let encoded_user =
        url::form_urlencoded::byte_serialize(user_json.as_bytes()).collect::<String>();
    Ok(format!(
        "auth_date={auth_date}&query_id=AAHdF6IQ&user={encoded_user}&hash={hash}"
    ))
}

async fn seed_state_and_history_dbs(
    data_dir: &Path,
    owner_id: i64,
    sub_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let state_db = data_dir.join("telegram-channel-outage-bot-state.db");
    let mut bot_state = BotPersistentState::default();
    bot_state.subscriptions.insert(
        sub_id.to_owned(),
        ChannelSubscriptionState {
            subscription_id: sub_id.to_owned(),
            channel_chat_id: owner_id.to_string(),
            channel_display_name: "Особисті повідомлення".to_owned(),
            owner_user_id: owner_id,
            region_id: "kyiv".to_owned(),
            city: String::new(),
            street: "вул. Хрещатик".to_owned(),
            house: "1".to_owned(),
            address_label: "м. Київ, вул. Хрещатик, 1".to_owned(),
            group_key: Some("GPV1.2".to_owned()),
            is_all_groups_subscription: false,
            enabled: true,
            notify_on_schedule_changes: true,
            notify_on_outage_info_changes: false,
            dtek_outage_emergency_only: false,
            notify_on_restoration_time_changes: true,
            reminder_minutes: 15,
            delete_old_message_on_schedule_update: false,
            created_at_utc: now,
            updated_at_utc: now,
            post_appearance_settings: Some(PostAppearanceSettings {
                image_template_id: "standard".to_owned(),
                ..PostAppearanceSettings::default()
            }),
            ..ChannelSubscriptionState::default()
        },
    );
    BotStateSqliteStore::new()
        .save_state(&state_db, &bot_state, None)
        .await?;

    // Seed resolved schedule history DB via real dtek-storage writer (with DTA1 compression).
    let hist_db = data_dir.join("telegram-channel-outage-bot-resolved-schedules.db");
    let sched_store = ResolvedAddressScheduleSqliteStore::new(true, true);

    // 2026-11-09 00:00 Europe/Kyiv (UTC+2) => 2026-11-08 22:00:00Z = 1794175200
    let today_epoch = 1_794_175_200_i64;
    let sched_v1 = json!({
        "fact": {
            "today": today_epoch,
            "update": "09.11.2026 08:00",
            "data": {
                today_epoch.to_string(): {
                    "GPV1.2": {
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
    })
    .to_string();
    let sched_v2 = json!({
        "fact": {
            "today": today_epoch,
            "update": "09.11.2026 11:00",
            "data": {
                today_epoch.to_string(): {
                    "GPV1.2": {
                        "1": "yes", "2": "yes", "3": "no", "4": "no",
                        "5": "no", "6": "yes", "7": "yes", "8": "yes",
                        "9": "yes", "10": "yes", "11": "yes", "12": "yes",
                        "13": "yes", "14": "yes", "15": "yes", "16": "yes",
                        "17": "yes", "18": "yes", "19": "yes", "20": "yes",
                        "21": "yes", "22": "yes", "23": "yes", "24": "yes"
                    }
                }
            }
        }
    })
    .to_string();

    for (captured_at_utc, schedule_json) in [
        (now - Duration::hours(3), sched_v1),
        (now - Duration::hours(1), sched_v2),
    ] {
        sched_store
            .append(
                &hist_db,
                ResolvedAddressScheduleEntry {
                    entry_id: 0,
                    captured_at_utc,
                    region_id: "kyiv".to_owned(),
                    subscription_key: sub_id.to_owned(),
                    city: String::new(),
                    street: "вул. Хрещатик".to_owned(),
                    house: "1".to_owned(),
                    group_key: "GPV1.2".to_owned(),
                    schedule_json,
                    ..ResolvedAddressScheduleEntry::default()
                },
            )
            .await?;
    }
    Ok(())
}

struct TestHarness {
    _tmp: TempDir,
    data_dir: std::path::PathBuf,
    now: DateTime<Utc>,
    state: Arc<WebAppState>,
}

struct HarnessOpts {
    auth_enabled: bool,
    valid_keys: bool,
    data_api_enabled: bool,
    api_prefix: &'static str,
    rate_limit: RateLimitConfig,
    house_error: Option<CatalogError>,
    render_mode: RenderMode,
    assistant_quota_exceeded: bool,
    create_inbox_dir: bool,
}

impl Default for HarnessOpts {
    fn default() -> Self {
        Self {
            auth_enabled: true,
            valid_keys: true,
            data_api_enabled: false,
            api_prefix: "api",
            rate_limit: RateLimitConfig::default(),
            house_error: None,
            render_mode: RenderMode::Ok,
            assistant_quota_exceeded: false,
            create_inbox_dir: true,
        }
    }
}

async fn build_harness(opts: HarnessOpts) -> anyhow::Result<TestHarness> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    let wwwroot = tmp.path().join("wwwroot");
    std::fs::create_dir_all(&data_dir)?;
    std::fs::create_dir_all(&wwwroot)?;
    if opts.create_inbox_dir {
        std::fs::create_dir_all(data_dir.join("webapp-inbox"))?;
    }
    std::fs::write(
        wwwroot.join("index.html"),
        "<!doctype html><html><body>SPA</body></html>",
    )?;
    std::fs::write(wwwroot.join("app.js"), "console.log('ok');")?;
    std::fs::write(wwwroot.join("favicon.ico"), [0u8, 1, 2, 3])?;

    let now = Utc
        .with_ymd_and_hms(2026, 11, 9, 12, 0, 0)
        .single()
        .ok_or_else(|| anyhow::anyhow!("fixed test timestamp invalid"))?;
    seed_state_and_history_dbs(&data_dir, 42, "SubAlpha", now).await?;

    let mut region_sources = BTreeMap::new();
    region_sources.insert(
        "kyiv".into(),
        "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
    );
    region_sources.insert(
        "kyiv_obl".into(),
        "https://www.dtek-krem.com.ua/ua/shutdowns".into(),
    );
    region_sources.insert(
        "cherkasy".into(),
        "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Cherkasyoblenergo.json"
            .into(),
    );

    let mut region_affiliations = BTreeMap::new();
    region_affiliations.insert("kyiv".into(), "м. Київ".into());
    region_affiliations.insert("kyiv_obl".into(), "Київська обл.".into());
    region_affiliations.insert("cherkasy".into(), "Черкаська обл.".into());

    let config = WebAppRuntimeConfig {
        api_path_prefix: opts.api_prefix.into(),
        environment_name: "Production".into(),
        auth_enabled: opts.auth_enabled,
        data_directory: data_dir.clone(),
        state_database_file_name: "telegram-channel-outage-bot-state.db".into(),
        resolved_schedule_database_file_name: "telegram-channel-outage-bot-resolved-schedules.db"
            .into(),
        data_api_enabled: opts.data_api_enabled,
        restrict_history_database_paths: opts.auth_enabled,
        time_zone_id: "Europe/Kyiv".into(),
        region_sources,
        region_affiliations,
        regions_without_city: vec!["kyiv".into(), "k".into()],
        wwwroot_dir: wwwroot,
        rate_limit: opts.rate_limit.clone(),
    };

    let auth_opts = if opts.valid_keys {
        TelegramWebAppAuthOptions {
            enabled: opts.auth_enabled,
            bot_token: TEST_BOT_TOKEN.into(),
            ..Default::default()
        }
    } else {
        TelegramWebAppAuthOptions {
            enabled: opts.auth_enabled,
            ..Default::default()
        }
    };

    let clock: Arc<dyn Clock> = Arc::new(TestClock(now));
    let catalog_backend: Arc<dyn AddressCatalogBackend> = Arc::new(FakeCatalog {
        house_error: opts.house_error,
    });
    let region_groups = Arc::new(RegionGroupCatalog::new(
        Arc::new(|_region| Box::pin(async { Ok(vec!["GPV1.1".into(), "GPV1.2".into()]) })),
        Arc::clone(&clock),
    ));
    let rate_limiter = Arc::new(WebAppRateLimiter::new(
        config.normalized_api_prefix(),
        opts.rate_limit,
    ));

    let state = Arc::new(WebAppState {
        config,
        clock: Arc::clone(&clock),
        token_verifier: Arc::new(CoreAuthTokenVerifier::from_options(&auth_opts)),
        owner_store: TelegramWebAppSubscriptionOwnerStore::new(),
        post_settings_store: PostSettingsStore::new(),
        resolved_schedule_store: ResolvedAddressScheduleReadStore::new(),
        assistant_sessions: TemplateAssistantSessionStore::new(&data_dir),
        draft_store: Arc::new(TemplateEditorDraftStore::new(clock)),
        region_groups,
        catalog_backend,
        image_backend: Arc::new(FakeRenderer {
            mode: opts.render_mode,
        }),
        template_backend: Arc::new(FakeTemplates),
        assistant_backend: Arc::new(FakeAssistant {
            quota_exceeded: opts.assistant_quota_exceeded,
            now,
        }),
        rate_limiter,
    });

    Ok(TestHarness {
        _tmp: tmp,
        data_dir,
        now,
        state,
    })
}

async fn read_json(resp: axum::response::Response) -> anyhow::Result<Value> {
    let bytes = resp.into_body().collect().await?.to_bytes();
    Ok(serde_json::from_slice(&bytes)?)
}

async fn read_text(resp: axum::response::Response) -> anyhow::Result<String> {
    let bytes = resp.into_body().collect().await?.to_bytes();
    Ok(String::from_utf8(bytes.to_vec())?)
}

#[tokio::test]
async fn core_catalog_routes_and_oe_region_visibility() {
    // 1. data_api_enabled = false hides OE regions
    let h = build_harness(HarnessOpts {
        auth_enabled: false,
        data_api_enabled: false,
        api_prefix: "api-stage",
        ..Default::default()
    })
    .await
    .unwrap();
    let app = build_router(Arc::clone(&h.state));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api-prefix")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(CONTENT_TYPE).unwrap(),
        "application/json; charset=utf-8"
    );
    assert_eq!(
        read_json(resp).await.unwrap(),
        json!({ "apiPrefix": "api-stage" })
    );

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api-stage/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap(), json!({ "ok": true }));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api-stage/regions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let regions = read_json(resp).await.unwrap();
    let ids: Vec<&str> = regions
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"kyiv"));
    assert!(ids.contains(&"kyiv_obl"));
    assert!(!ids.contains(&"cherkasy"));

    // 2. data_api_enabled = true exposes OE regions, unnamed street, and numeric group order
    let h2 = build_harness(HarnessOpts {
        auth_enabled: false,
        data_api_enabled: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let app2 = build_router(Arc::clone(&h2.state));

    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/regions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ids2: Vec<String> = read_json(resp)
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids2.contains(&"cherkasy".to_string()));

    // Cities
    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/cities?regionId=kyiv_obl&q=%D0%91%D1%80%D0%BE%D0%B2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap(), json!(["м. Бровари"]));

    // Streets: unnamed street "" included when city has it
    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/streets?regionId=kyiv_obl&city=%D1%81.%20%D0%91%D0%B5%D0%B7%D0%B2%D1%83%D0%BB%D0%B8%D1%87%D0%BD%D0%B5&prefetch=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let streets = read_json(resp).await.unwrap();
    assert_eq!(streets, json!(["", "вул. Шевченка"]));

    // Houses: explicit empty `street=` allowed for regional unnamed street, whitespace rejected
    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/houses?regionId=kyiv_obl&city=%D1%81.%20%D0%91%D0%B5%D0%B7%D0%B2%D1%83%D0%BB%D0%B8%D1%87%D0%BD%D0%B5&street=")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp).await.unwrap(),
        json!(["1", "1-А", "10", "2"])
    );

    let resp_ws = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/houses?regionId=kyiv_obl&city=%D1%81.%20%D0%91%D0%B5%D0%B7%D0%B2%D1%83%D0%BB%D0%B8%D1%87%D0%BD%D0%B5&street=%20")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ws.status(), StatusCode::BAD_REQUEST);

    // Address group resolution
    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/address-group?regionId=kyiv&street=%D0%B2%D1%83%D0%BB.%20%D0%A5%D1%80%D0%B5%D1%89%D0%B0%D1%82%D0%B8%D0%BA&house=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let grp = read_json(resp).await.unwrap();
    assert_eq!(grp["resolved"], true);
    assert_eq!(grp["groupKey"], "GPV1.2");

    // Groups sorted numerically: GPV1.1, GPV1.2, GPV1.10, GPV2.1
    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/groups?regionId=kyiv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp).await.unwrap(),
        json!(["GPV1.1", "GPV1.2", "GPV1.10", "GPV2.1"])
    );
}

#[tokio::test]
async fn upstream_unavailable_maps_to_rfc7807_503_with_retry_after_and_code() {
    let h = build_harness(HarnessOpts {
        auth_enabled: false,
        house_error: Some(CatalogError::DataApiUnavailable {
            code: "collection_pending".into(),
            retry_after_seconds: 30,
        }),
        ..Default::default()
    })
    .await
    .unwrap();
    let app = build_router(Arc::clone(&h.state));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/houses?regionId=kyiv&street=Main")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers().get(CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "30");
    let body = read_json(resp).await.unwrap();
    assert_eq!(body["code"], "collection_pending");
    assert_eq!(body["status"], 503);
}

#[tokio::test]
async fn auth_middleware_enforces_hmac_scopes_and_live_sqlite_binary_ownership() {
    let h = build_harness(HarnessOpts::default()).await.unwrap();
    let app = build_router(Arc::clone(&h.state));
    let init_owner = sign_init_data(TEST_BOT_TOKEN, 42, h.now.timestamp()).unwrap();
    let init_stranger = sign_init_data(TEST_BOT_TOKEN, 99, h.now.timestamp()).unwrap();
    let catalog_launch =
        TelegramWebAppLaunchToken::issue(TEST_BOT_TOKEN, 42, None, h.now, None).unwrap();
    let sub_launch =
        TelegramWebAppLaunchToken::issue(TEST_BOT_TOKEN, 42, Some("SubAlpha"), h.now, None)
            .unwrap();

    // Unauthenticated API call -> 401 + no-store + no-cache (no nosniff)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/regions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resp.headers().get(CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(resp.headers().get(PRAGMA).unwrap(), "no-cache");
    assert!(resp.headers().get("x-content-type-options").is_none());

    // Valid catalog launch works on /regions, rejected with 404 on /post-settings
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/regions")
                .header("X-Telegram-Launch", &catalog_launch)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/post-settings?subscriptionId=SubAlpha")
                .header("X-Telegram-Launch", &catalog_launch)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Valid subscription launch + initData works on owned subscriptionId
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/post-settings?subscriptionId=SubAlpha")
                .header("X-Telegram-Init-Data", &init_owner)
                .header("X-Telegram-Launch", &sub_launch)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let settings_json = read_json(resp).await.unwrap();
    assert_eq!(settings_json["subscriptionId"], "SubAlpha");
    assert_eq!(settings_json["isGroupOnlySubscription"], false);

    // Case-alias subscriptionId (COLLATE BINARY) -> 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/post-settings?subscriptionId=subalpha")
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Duplicate subscriptionId parameter -> 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/post-settings?subscriptionId=SubAlpha&subscriptionId=Other")
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Non-owner user -> 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/post-settings?subscriptionId=SubAlpha")
                .header("X-Telegram-Init-Data", &init_stranger)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Mismatched user between initData and launch -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/regions")
                .header("X-Telegram-Init-Data", &init_stranger)
                .header("X-Telegram-Launch", &catalog_launch)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Missing keys under auth_enabled -> 503
    let h_nokeys = build_harness(HarnessOpts {
        auth_enabled: true,
        valid_keys: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let resp = build_router(Arc::clone(&h_nokeys.state))
        .oneshot(
            Request::builder()
                .uri("/api/regions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn schedule_image_and_last_change_routes_work_and_map_render_errors() {
    let h = build_harness(HarnessOpts::default()).await.unwrap();
    let app = build_router(Arc::clone(&h.state));
    let init_owner = sign_init_data(TEST_BOT_TOKEN, 42, h.now.timestamp()).unwrap();

    // schedule-image OK
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/schedule-image?subscriptionId=SubAlpha&day=today")
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        resp.headers().get("x-schedule-subscription-id").unwrap(),
        "SubAlpha"
    );
    assert_eq!(
        resp.headers().get("x-schedule-source-type").unwrap(),
        "last-change"
    );
    assert!(resp
        .headers()
        .get("x-schedule-last-changed-at-utc")
        .is_some());
    assert!(resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("schedule-SubAlpha-today.png"));

    // schedule-last-change OK
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/schedule-last-change?subscriptionId=SubAlpha&day=today")
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let change = read_json(resp).await.unwrap();
    assert_eq!(change["subscriptionId"], "SubAlpha");
    assert!(change["lastChangedAtUtc"].as_str().is_some());
    assert!(change["lastChangedEntryId"].as_i64().is_some());
    assert_eq!(change["slots"].as_array().unwrap().len(), 24);

    // Busy queue -> 503 + Retry-After: 5
    let h_busy = build_harness(HarnessOpts {
        auth_enabled: false,
        render_mode: RenderMode::Busy,
        ..Default::default()
    })
    .await
    .unwrap();
    let resp = build_router(Arc::clone(&h_busy.state))
        .oneshot(
            Request::builder()
                .uri("/api/schedule-image?subscriptionId=SubAlpha&day=today")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "5");

    // Render failure -> 502
    let h_fail = build_harness(HarnessOpts {
        auth_enabled: false,
        render_mode: RenderMode::Failed,
        ..Default::default()
    })
    .await
    .unwrap();
    let resp = build_router(Arc::clone(&h_fail.state))
        .oneshot(
            Request::builder()
                .uri("/api/schedule-image?subscriptionId=SubAlpha&day=today")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn inline_submissions_require_dual_auth_and_reject_duplicate_keys() {
    let h = build_harness(HarnessOpts::default()).await.unwrap();
    let app = build_router(Arc::clone(&h.state));
    let init_owner = sign_init_data(TEST_BOT_TOKEN, 42, h.now.timestamp()).unwrap();
    let launch_id = TelegramWebAppLaunchToken::new_launch_id();
    let launch_token =
        TelegramWebAppLaunchToken::issue(TEST_BOT_TOKEN, 42, None, h.now, Some(&launch_id))
            .unwrap();

    let payload = json!({
        "type": "addressSelection",
        "launchId": launch_id,
        "launchToken": launch_token,
        "regionId": "kyiv",
        "street": "вул. Хрещатик",
        "house": "1"
    })
    .to_string();

    // Missing initData -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/submissions")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Telegram-Launch", &launch_token)
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Duplicate JSON key rejected with 400
    let dup_payload = format!(
        r#"{{"type":"addressSelection","type":"addressSelection","launchId":"{launch_id}","launchToken":"{launch_token}","regionId":"kyiv"}}"#
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/submissions")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Telegram-Init-Data", &init_owner)
                .header("X-Telegram-Launch", &launch_token)
                .body(Body::from(dup_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Valid dual-auth submission -> 202 Accepted
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/submissions")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Telegram-Init-Data", &init_owner)
                .header("X-Telegram-Launch", &launch_token)
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let created = read_json(resp).await.unwrap();
    assert_eq!(created["status"], "pending");

    // GET /api/submissions/{launchId} -> 200 pending
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/submissions/{launch_id}"))
                .header("X-Telegram-Init-Data", &init_owner)
                .header("X-Telegram-Launch", &launch_token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap()["status"], "pending");

    // Missing webapp-inbox/ directory -> 503
    let h_no_inbox = build_harness(HarnessOpts {
        create_inbox_dir: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let resp = build_router(Arc::clone(&h_no_inbox.state))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/submissions")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Telegram-Init-Data", &init_owner)
                .header("X-Telegram-Launch", &launch_token)
                .body(Body::from(
                    json!({
                        "type": "addressSelection",
                        "launchId": launch_id,
                        "launchToken": launch_token,
                        "regionId": "kyiv",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn template_editor_routes_cors_grants_and_assistant_endpoints() {
    let h = build_harness(HarnessOpts::default()).await.unwrap();
    let app = build_router(Arc::clone(&h.state));
    let init_owner = sign_init_data(TEST_BOT_TOKEN, 42, h.now.timestamp()).unwrap();

    // 1. Public catalog (field ordering `"scope"` first, no CORS header)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/template-editor/catalog?scope=address")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    let raw = read_text(resp).await.unwrap();
    assert!(raw.starts_with(r#"{"scope":"address","imageTemplateDefaultCss":"#));

    // 2. Create draft session (requires Telegram auth + owned subscriptionId) -> returns token + assistantToken
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/template-editor-sessions?subscriptionId=SubAlpha")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::from(
                    json!({
                        "scope": "address",
                        "html": VALID_HTML,
                        "filename": "my-theme.html"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let sess = read_json(resp).await.unwrap();
    let draft_token = sess["token"].as_str().unwrap().to_string();
    let assistant_token = sess["assistantToken"].as_str().unwrap().to_string();
    assert_eq!(sess["fileName"], "my-theme.html");

    // 3. Public read draft with X-Template-Editor-Token
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/template-editor/draft")
                .header("X-Template-Editor-Token", &draft_token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap()["html"], VALID_HTML);

    // 4. GET & HEAD /api/template-editor/download/{token} emit CORS header ONLY here
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/template-editor/download/{draft_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "https://web.telegram.org"
    );
    assert_eq!(read_text(resp).await.unwrap(), VALID_HTML);

    let resp_head = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/api/template-editor/download/0000000000000000000000000000000000000000000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_head.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        resp_head
            .headers()
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "https://web.telegram.org"
    );
    assert!(resp_head
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .is_empty());

    // 5. POST /api/template-editor/download form CRLF normalization
    let form_body = format!(
        "html={}&filename=custom.html",
        url::form_urlencoded::byte_serialize(
            b"<!doctype html>\r\n<html><head></head><body>{{schedule}}</body></html>"
        )
        .collect::<String>()
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/template-editor/download")
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let dl = read_text(resp).await.unwrap();
    assert!(!dl.contains("\r\n"));

    // 6. Grant-scoped subscription read + apply (unchanged preset stays "dark") + apply status
    let state_db = h.data_dir.join("telegram-channel-outage-bot-state.db");
    let grant = TemplateEditorGrantStore::issue(&state_db, 42, "SubAlpha", h.now)
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/template-editor/subscription?assistant=1")
                .header("X-Template-Editor-Grant", &grant)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sub_info = read_json(resp).await.unwrap();
    assert_eq!(sub_info["presetId"], "standard");
    assert!(sub_info["assistantToken"].as_str().is_some());

    let dark_html = VALID_HTML.replace("<head>", "<head><style>body{color:#fff}</style>");
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/template-editor/apply")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Template-Editor-Grant", &grant)
                .body(Body::from(
                    json!({
                        "html": dark_html,
                        "presetId": "dark",
                        "delivery": "quiet"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let applied = read_json(resp).await.unwrap();
    assert_eq!(applied["templateId"], "dark");
    let submission_id = applied["submissionId"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/template-editor/apply/{submission_id}"))
                .header("X-Template-Editor-Grant", &grant)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap()["status"], "pending");

    // 7. Assistant status: anonymous vs assistant token vs mutual exclusion with Telegram header
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/template-editor/assistant/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap()["authenticated"], false);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/template-editor/assistant/status")
                .header("X-Template-Assistant-Token", &assistant_token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap()["authenticated"], true);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/template-editor/assistant/status")
                .header("X-Template-Assistant-Token", &assistant_token)
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 8. Assistant generate: strict 3-key check & valid reply
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/template-editor/assistant")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Template-Assistant-Token", &assistant_token)
                .body(Body::from(
                    json!({ "prompt": "dark", "html": VALID_HTML, "scope": "address", "extra": "x" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/template-editor/assistant")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Template-Assistant-Token", &assistant_token)
                .body(Body::from(
                    json!({ "prompt": "dark", "html": VALID_HTML, "scope": "address" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await.unwrap()["totalTokens"], 700);

    // Quota exceeded -> 429 + Retry-After
    let h_quota = build_harness(HarnessOpts {
        assistant_quota_exceeded: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let resp = build_router(Arc::clone(&h_quota.state))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/template-editor/assistant")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Telegram-Init-Data", &init_owner)
                .body(Body::from(
                    json!({ "prompt": "dark", "html": VALID_HTML, "scope": "address" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().get(RETRY_AFTER).is_some());
}

#[tokio::test]
async fn rate_limiter_query_guard_static_headers_and_boot_guards() {
    // Tight upstream limit: general 12/min (burst 6), upstream 2/min (burst 1)
    let h = build_harness(HarnessOpts {
        auth_enabled: false,
        rate_limit: RateLimitConfig {
            enabled: true,
            requests_per_minute: 12,
            upstream_requests_per_minute: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let app = build_router(Arc::clone(&h.state));

    // Query guard: >64 key or >256 UTF-16 value -> 400
    let long_key = "k".repeat(65);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/template-editor/catalog?{long_key}=1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        read_json(resp).await.unwrap(),
        json!({ "error": "Запит задовгий." })
    );

    // Upstream rate limit: 1st succeeds, 2nd hits 429; /health still 200
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/groups?regionId=kyiv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/groups?regionId=kyiv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(r2.headers().get(RETRY_AFTER).is_some());
    assert_eq!(
        read_json(r2).await.unwrap(),
        json!({ "error": "Забагато запитів. Зачекайте кілька секунд і повторіть." })
    );

    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    // Static files & SPA fallback
    let root = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    assert!(root.headers().get(CACHE_CONTROL).is_none());

    let idx = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(idx.status(), StatusCode::OK);
    assert_eq!(
        idx.headers().get(CACHE_CONTROL).unwrap(),
        "no-store, no-cache, must-revalidate, max-age=0, proxy-revalidate"
    );
    assert_eq!(idx.headers().get(EXPIRES).unwrap(), "0");
    assert_eq!(idx.headers().get("surrogate-control").unwrap(), "no-store");

    let missing_api = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/does-not-exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_api.status(), StatusCode::NOT_FOUND);

    // Fail-closed startup boot guards via dtek_core::config::load_webapp_config
    let tmp = TempDir::new().unwrap();
    let mut prod_env = HashMap::new();
    prod_env.insert("ASPNETCORE_ENVIRONMENT".into(), "Production".into());
    assert!(load_webapp_config(tmp.path(), &prod_env).is_err());

    let mut stage_bad_keys = HashMap::new();
    stage_bad_keys.insert("ASPNETCORE_ENVIRONMENT".into(), "Staging".into());
    stage_bad_keys.insert("TelegramWebAppAuth__Enabled".into(), "true".into());
    stage_bad_keys.insert(
        "TelegramWebAppAuth__InitDataSecret".into(),
        "not-32-bytes".into(),
    );
    assert!(load_webapp_config(tmp.path(), &stage_bad_keys).is_err());

    let mut prod_ok = HashMap::new();
    prod_ok.insert("ASPNETCORE_ENVIRONMENT".into(), "Production".into());
    prod_ok.insert("TelegramWebAppAuth__Enabled".into(), "true".into());
    prod_ok.insert("TelegramWebAppAuth__BotToken".into(), TEST_BOT_TOKEN.into());
    let loaded = load_webapp_config(tmp.path(), &prod_ok).unwrap();
    assert!(loaded.webapp.restrict_history_database_paths);
    let runtime = WebAppRuntimeConfig::from_loaded(&loaded, tmp.path().join("wwwroot")).unwrap();
    assert!(runtime.restrict_history_database_paths);
}

#[tokio::test]
async fn template_editor_grant_revalidates_live_subscription_owner_and_catalog_502_sanitizes_detail(
) {
    let h = build_harness(HarnessOpts {
        auth_enabled: false,
        house_error: Some(CatalogError::BadGateway(
            "http://127.0.0.1:18890 internal proxy failure".into(),
        )),
        rate_limit: RateLimitConfig {
            enabled: true,
            requests_per_minute: 2,
            upstream_requests_per_minute: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let app = build_router(Arc::clone(&h.state));

    // Stale grant whose owner_user_id (99) no longer owns SubAlpha (owned by 42) -> 404 Not Found.
    let state_db = h.data_dir.join("telegram-channel-outage-bot-state.db");
    let stale_grant = TemplateEditorGrantStore::issue(&state_db, 99, "SubAlpha", h.now)
        .await
        .unwrap();

    let mut req_sub = Request::builder()
        .uri("/api/template-editor/subscription?assistant=1")
        .header("X-Template-Editor-Grant", &stale_grant)
        .body(Body::empty())
        .unwrap();
    req_sub
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [198, 51, 100, 1],
            50001,
        ))));
    let resp_sub = app.clone().oneshot(req_sub).await.unwrap();
    assert_eq!(resp_sub.status(), StatusCode::NOT_FOUND);

    let mut req_apply = Request::builder()
        .method(Method::POST)
        .uri("/api/template-editor/apply")
        .header(CONTENT_TYPE, "application/json")
        .header("X-Template-Editor-Grant", &stale_grant)
        .body(Body::from(
            json!({ "html": VALID_HTML, "presetId": "custom", "delivery": "quiet" }).to_string(),
        ))
        .unwrap();
    req_apply
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [198, 51, 100, 2],
            50002,
        ))));
    let resp_apply = app.clone().oneshot(req_apply).await.unwrap();
    assert_eq!(resp_apply.status(), StatusCode::NOT_FOUND);

    // BadGateway upstream detail must not leak internal proxy URLs to clients.
    let mut req_502 = Request::builder()
        .uri("/api/houses?regionId=kyiv&street=Main")
        .header("X-Real-IP", "198.51.100.10")
        .body(Body::empty())
        .unwrap();
    req_502
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            54321,
        ))));
    let resp_502 = app.clone().oneshot(req_502).await.unwrap();
    assert_eq!(resp_502.status(), StatusCode::BAD_GATEWAY);
    let body_502 = read_json(resp_502).await.unwrap();
    assert_eq!(body_502["detail"], "Failed to load houses.");
    assert!(!body_502.to_string().contains("18890"));

    // Distinct X-Real-IP behind loopback nginx gets its own rate-limit bucket (not shared 127.0.0.1).
    let mut req_ip1_second = Request::builder()
        .uri("/api/regions")
        .header("X-Real-IP", "198.51.100.10")
        .body(Body::empty())
        .unwrap();
    req_ip1_second
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            54321,
        ))));
    assert_eq!(
        app.clone().oneshot(req_ip1_second).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let mut req_ip2 = Request::builder()
        .uri("/api/regions")
        .header("X-Real-IP", "198.51.100.11")
        .body(Body::empty())
        .unwrap();
    req_ip2
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            54322,
        ))));
    assert_eq!(app.oneshot(req_ip2).await.unwrap().status(), StatusCode::OK);
}
