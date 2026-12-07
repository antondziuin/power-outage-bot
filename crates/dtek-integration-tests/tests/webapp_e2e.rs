//! E2E-02: Full 23-route live Axum HTTP integration suite for `dtek-webapp`.
//!
//! Spins up a real TCP `axum::serve` instance with:
//! - Real `CoreAuthTokenVerifier` (`dtek-core` constant-time HMAC-SHA256)
//! - Real SQLite stores (`dtek-storage`: `state.db`, `resolved-schedules.db`,
//!   `webapp-inbox/webapp-submissions.db`, `template-assistant-quota.db`,
//!   `template-assistant-sessions.db`)
//! - Real `RenderTemplateCatalogBackend` (`dtek-render` reading shipped `templates/html/`)
//! - Real `web/wwwroot/` static assets
//! - Live `reqwest::Client` exercising all 23 routes, auth/HMAC/scope/ownership `404`,
//!   query-length `400`, rate-limit `429`, ProblemDetails `503`, CORS header placement,
//!   static no-cache headers, and SPA fallback!

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use dtek_bot_logic::adapters::{
    SqliteBotStateStoreAdapter, SqliteDataApiStateStoreAdapter, SqliteOperationalStoresAdapter,
};
use dtek_bot_logic::fsm::helpers::TEMPLATE_EDITOR_SUBMISSION_SCOPE as BOT_TEMPLATE_EDITOR_SCOPE;
use dtek_bot_logic::fsm::webapp::process_pending_webapp_submissions;
use dtek_bot_logic::ports::{BotPorts, BotRuntimeConfig};
use dtek_bot_logic::state::BotRuntimeState;
use dtek_bot_logic::test_doubles::MockBotHarness;
use dtek_core::auth::TelegramWebAppLaunchToken;
use dtek_core::config::{TelegramAddressWebAppOptions, TelegramWebAppAuthOptions};
use dtek_core::models::{
    BotPersistentState, ChannelSubscriptionState, PostAppearanceSettings,
    ResolvedAddressScheduleEntry,
};
use dtek_storage::template_editor_grants::TEMPLATE_EDITOR_SUBMISSION_SCOPE;
use dtek_storage::{
    BotStateSqliteStore, PostSettingsStore, ResolvedAddressScheduleReadStore,
    ResolvedAddressScheduleSqliteStore, TelegramWebAppSubmissionStore,
    TelegramWebAppSubscriptionOwnerStore, TemplateAssistantQuotaConfig,
    TemplateAssistantQuotaStore, TemplateAssistantSessionStore, TemplateEditorGrantStore,
};
use dtek_webapp::adapters::{CoreAuthTokenVerifier, RenderTemplateCatalogBackend};
use dtek_webapp::backend::{
    AddressCatalogBackend, AddressGroupResolution, AddressLineDto, AssistantError,
    AssistantReplyDto, AssistantStatusDto, AssistantUsageDto, CatalogError, ImageRenderError,
    ScheduleImageBackend, TemplateAssistantBackend,
};
use dtek_webapp::clock::Clock;
use dtek_webapp::draft_store::TemplateEditorDraftStore;
use dtek_webapp::rate_limit::{RateLimitConfig, WebAppRateLimiter};
use dtek_webapp::region_groups::RegionGroupCatalog;
use dtek_webapp::routes::build_router;
use dtek_webapp::state::{WebAppRuntimeConfig, WebAppState};
use hmac::{Hmac, Mac};
use reqwest::header::{
    ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_TYPE, EXPIRES, PRAGMA, RETRY_AFTER,
};
use serde_json::{json, Value};
use sha2::Sha256;
use tempfile::TempDir;
use tokio::net::TcpListener;

const BOT_TOKEN: &str = "777777:E2E_WEBAPP_INTEGRATION_TEST_TOKEN_SECRET";
const VALID_CUSTOM_HTML: &str = "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\"><style>.x{color:#182a4a}</style></head><body data-schedule-layout=\"numeric\"><main data-schedule-container><h1>{{region}}</h1>{{schedule}}</main></body></html>";

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
}

struct E2eCatalogBackend;

#[async_trait]
impl AddressCatalogBackend for E2eCatalogBackend {
    async fn fetch_city_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
    ) -> Result<Vec<String>, CatalogError> {
        Ok(vec!["с. Тестове".into(), "м. Бровари".into()])
    }

    async fn fetch_street_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
        _include_city: bool,
        city: &str,
    ) -> Result<Vec<String>, CatalogError> {
        if city == "с. Тестове" {
            Ok(vec![String::new(), "вул. Шевченка".into()])
        } else {
            Ok(vec!["вул. Хрещатик".into(), "вул. Кам’янська".into()])
        }
    }

    async fn fetch_house_candidates(
        &self,
        _region_id: &str,
        _source_url: &str,
        _include_city: bool,
        _city: &str,
        street: &str,
    ) -> Result<Vec<String>, CatalogError> {
        if street == "PENDING_STREET" {
            return Err(CatalogError::DataApiUnavailable {
                code: "collection_pending".into(),
                retry_after_seconds: 30,
            });
        }
        Ok(vec!["1".into(), "7".into(), "10А".into()])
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
            group_key: "GPV1.1".into(),
            group_label: "1.1".into(),
            lines: vec![AddressLineDto {
                id: "line-1".into(),
                label: "Лінія 1".into(),
                group_key: "GPV1.1".into(),
                group_label: "1.1".into(),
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
            "GPV10.1".into(),
            "GPV1.10".into(),
            "GPV2.1".into(),
            "GPV1.2".into(),
        ])
    }
}

struct E2eImageBackend;

#[async_trait]
impl ScheduleImageBackend for E2eImageBackend {
    async fn render_day_png(
        &self,
        _normalized_schedule_json: &str,
        _group_key: &str,
        _day_epoch: i64,
        _day_selector: &str,
        _address_label: &str,
    ) -> Result<Vec<u8>, ImageRenderError> {
        Ok(vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
    }
}

struct E2eAssistantBackend {
    quota: Arc<TemplateAssistantQuotaStore>,
    now: DateTime<Utc>,
}

#[async_trait]
impl TemplateAssistantBackend for E2eAssistantBackend {
    async fn status(&self, user_id: Option<i64>) -> Result<AssistantStatusDto, AssistantError> {
        let resets_at = self.now + Duration::hours(12);
        if let Some(uid) = user_id {
            let usage = self
                .quota
                .get(uid, self.now)
                .await
                .map_err(|_| AssistantError::StorageUnavailable)?;
            Ok(AssistantStatusDto {
                enabled: true,
                authenticated: true,
                daily_limit: usage.daily_limit,
                used_tokens: usage.used_tokens,
                remaining_tokens: usage.remaining_tokens,
                resets_at: usage.resets_at,
            })
        } else {
            Ok(AssistantStatusDto {
                enabled: true,
                authenticated: false,
                daily_limit: 100_000,
                used_tokens: 0,
                remaining_tokens: 100_000,
                resets_at,
            })
        }
    }

    async fn generate(
        &self,
        user_id: i64,
        _prompt: &str,
        html: &str,
        _scope: &str,
    ) -> Result<AssistantReplyDto, AssistantError> {
        let attempt = self
            .quota
            .try_reserve(user_id, 500, self.now)
            .await
            .map_err(|_| AssistantError::StorageUnavailable)?;
        let Some(res) = attempt.reservation else {
            return Err(AssistantError::Api {
                status_code: 429,
                code: "quota_exceeded".into(),
                message: "Денний ліміт вичерпано.".into(),
                usage: Some(AssistantUsageDto {
                    daily_limit: attempt.usage.daily_limit,
                    used_tokens: attempt.usage.used_tokens,
                    remaining_tokens: attempt.usage.remaining_tokens,
                    resets_at: attempt.usage.resets_at,
                }),
            });
        };
        self.quota
            .settle(&res, 250)
            .await
            .map_err(|_| AssistantError::StorageUnavailable)?;
        let after = self
            .quota
            .get(user_id, self.now)
            .await
            .map_err(|_| AssistantError::StorageUnavailable)?;
        Ok(AssistantReplyDto {
            message: "Оновлено стиль.".into(),
            html: html.to_string(),
            usage: AssistantUsageDto {
                daily_limit: after.daily_limit,
                used_tokens: after.used_tokens,
                remaining_tokens: after.remaining_tokens,
                resets_at: after.resets_at,
            },
            input_tokens: 150,
            output_tokens: 100,
            total_tokens: 250,
        })
    }
}

fn build_signed_init_data(
    user_id: i64,
    now: DateTime<Utc>,
) -> Result<String, Box<dyn std::error::Error>> {
    let secret = TelegramWebAppLaunchToken::derive_init_data_secret(BOT_TOKEN)?;
    let auth_date = (now.timestamp() - 30).to_string();
    let user_raw = format!(r#"{{"id":{user_id},"first_name":"Tester"}}"#);
    let check_string = format!("auth_date={auth_date}\nquery_id=AAHdF6IQ\nuser={user_raw}");
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret)?;
    mac.update(check_string.as_bytes());
    let hash = hex::encode(mac.finalize().into_bytes());
    let user_enc = url::form_urlencoded::byte_serialize(user_raw.as_bytes()).collect::<String>();
    Ok(format!(
        "query_id=AAHdF6IQ&user={user_enc}&auth_date={auth_date}&hash={hash}"
    ))
}

async fn spawn_live_webapp(
    tmp: &TempDir,
    now: DateTime<Utc>,
    rate_limit: RateLimitConfig,
) -> Result<(SocketAddr, PathBuf, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let data_dir = tmp.path().to_path_buf();
    std::fs::create_dir_all(data_dir.join("webapp-inbox"))?;

    // Seed real state.db with owned ("OwnedSub", user 42) and foreign ("ForeignSub", user 99).
    let state_db = data_dir.join("telegram-channel-outage-bot-state.db");
    let mut state = BotPersistentState::default();
    state.subscriptions.insert(
        "OwnedSub".into(),
        ChannelSubscriptionState {
            subscription_id: "OwnedSub".into(),
            channel_chat_id: "-1001".into(),
            channel_display_name: "Home Kyiv".into(),
            owner_user_id: 42,
            region_id: "kyiv".into(),
            city: String::new(),
            street: "вул. Хрещатик".into(),
            house: "1".into(),
            address_label: "вул. Хрещатик, 1".into(),
            group_key: Some("GPV1.1".into()),
            enabled: true,
            created_at_utc: now - Duration::days(1),
            updated_at_utc: now,
            post_appearance_settings: Some(PostAppearanceSettings {
                image_template_id: "dark".into(),
                header_text: Some("Owner Header".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    state.subscriptions.insert(
        "ForeignSub".into(),
        ChannelSubscriptionState {
            subscription_id: "ForeignSub".into(),
            channel_chat_id: "-1002".into(),
            channel_display_name: "Other User".into(),
            owner_user_id: 99,
            region_id: "kyiv".into(),
            city: String::new(),
            street: "вул. Чужа".into(),
            house: "2".into(),
            address_label: "вул. Чужа, 2".into(),
            group_key: Some("GPV2.1".into()),
            enabled: true,
            created_at_utc: now - Duration::days(1),
            updated_at_utc: now,
            ..Default::default()
        },
    );
    BotStateSqliteStore::new()
        .save_state(&state_db, &state, None)
        .await?;

    // Seed real resolved-schedules.db with a Kyiv schedule for "OwnedSub".
    let resolved_db = data_dir.join("telegram-channel-outage-bot-resolved-schedules.db");
    let day_epoch = dtek_core::time::local_day_epoch(
        chrono::NaiveDate::from_ymd_opt(2026, 11, 9).ok_or("invalid fixture date")?,
        dtek_core::time::KYIV_TZ,
    );
    let schedule_json = json!({
        "fact": {
            "today": day_epoch,
            "update": "09.11.2026 10:00",
            "data": {
                day_epoch.to_string(): {
                    "GPV1.1": { "1": "no", "2": "no", "3": "yes" }
                }
            }
        }
    })
    .to_string();
    ResolvedAddressScheduleSqliteStore::new(true, true)
        .append(
            &resolved_db,
            ResolvedAddressScheduleEntry {
                captured_at_utc: now - Duration::minutes(10),
                region_id: "kyiv".into(),
                subscription_key: "OwnedSub".into(),
                city: String::new(),
                street: "вул. Хрещатик".into(),
                house: "1".into(),
                group_key: "GPV1.1".into(),
                schedule_json,
                ..Default::default()
            },
        )
        .await?;

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let wwwroot_dir = repo_root.join("web/wwwroot");
    let templates_dir = repo_root.join("templates/html");

    let mut region_sources = BTreeMap::new();
    region_sources.insert(
        "kyiv".into(),
        "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
    );
    region_sources.insert(
        "kyiv_obl".into(),
        "https://www.dtek-krem.com.ua/ua/shutdowns".into(),
    );
    region_sources.insert("lviv".into(), "https://poweron.loe.lviv.ua/".into());

    let mut region_affiliations = BTreeMap::new();
    region_affiliations.insert("kyiv".into(), "м. Київ".into());
    region_affiliations.insert("kyiv_obl".into(), "Київська область".into());
    region_affiliations.insert("lviv".into(), "Львівська область".into());

    let cfg = WebAppRuntimeConfig {
        api_path_prefix: "api-stage".into(),
        environment_name: "Production".into(),
        auth_enabled: true,
        data_directory: data_dir.clone(),
        state_database_file_name: "telegram-channel-outage-bot-state.db".into(),
        resolved_schedule_database_file_name: "telegram-channel-outage-bot-resolved-schedules.db"
            .into(),
        data_api_enabled: true,
        restrict_history_database_paths: true,
        time_zone_id: "Europe/Kyiv".into(),
        region_sources,
        region_affiliations,
        regions_without_city: vec!["kyiv".into()],
        wwwroot_dir,
        rate_limit: rate_limit.clone(),
    };

    let auth_opts = TelegramWebAppAuthOptions {
        enabled: true,
        bot_token: BOT_TOKEN.into(),
        ..Default::default()
    };
    let webapp_opts = TelegramAddressWebAppOptions {
        template_directory: templates_dir.to_string_lossy().into_owned(),
        template_file_name: "day-template.html".into(),
        ..Default::default()
    };
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));
    let catalog: Arc<dyn AddressCatalogBackend> = Arc::new(E2eCatalogBackend);
    let quota_store = Arc::new(TemplateAssistantQuotaStore::new(
        TemplateAssistantQuotaConfig {
            data_directory: data_dir.clone(),
            quota_database_file_name: "template-assistant-quota.db".into(),
            daily_token_limit: 100_000,
            time_zone_id: "Europe/Kyiv".into(),
        },
    ));

    let app_state = Arc::new(WebAppState {
        config: cfg.clone(),
        clock: Arc::clone(&clock),
        token_verifier: Arc::new(CoreAuthTokenVerifier::from_options(&auth_opts)),
        owner_store: TelegramWebAppSubscriptionOwnerStore::new(),
        post_settings_store: PostSettingsStore::new(),
        resolved_schedule_store: ResolvedAddressScheduleReadStore::new(),
        assistant_sessions: TemplateAssistantSessionStore::new(&data_dir),
        draft_store: Arc::new(TemplateEditorDraftStore::new(Arc::clone(&clock))),
        region_groups: Arc::new(RegionGroupCatalog::new(
            Arc::new(|_region| {
                Box::pin(async {
                    Ok(vec![
                        "GPV1.1".to_string(),
                        "GPV1.2".to_string(),
                        "GPV2.1".to_string(),
                    ])
                })
            }),
            Arc::clone(&clock),
        )),
        catalog_backend: catalog,
        image_backend: Arc::new(E2eImageBackend),
        template_backend: Arc::new(RenderTemplateCatalogBackend::from_options(
            &webapp_opts,
            None,
        )),
        assistant_backend: Arc::new(E2eAssistantBackend {
            quota: quota_store,
            now,
        }),
        rate_limiter: Arc::new(WebAppRateLimiter::new(
            cfg.normalized_api_prefix(),
            rate_limit,
        )),
    });

    let router = build_router(app_state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok((addr, state_db, handle))
}

#[tokio::test]
async fn live_axum_all_23_routes_auth_middleware_and_static_wwwroot_contracts() {
    let tmp = TempDir::new().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();
    let (addr, state_db, server_handle) = spawn_live_webapp(
        &tmp,
        now,
        RateLimitConfig {
            enabled: true,
            requests_per_minute: 200,
            upstream_requests_per_minute: 100,
        },
    )
    .await
    .unwrap();
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();
    let init_data = build_signed_init_data(42, now).unwrap();
    let sub_launch =
        TelegramWebAppLaunchToken::issue(BOT_TOKEN, 42, Some("OwnedSub"), now, None).unwrap();
    let catalog_launch = TelegramWebAppLaunchToken::issue(BOT_TOKEN, 42, None, now, None).unwrap();

    // 1. Public core endpoints: /api-prefix & /{p}/health
    let r = http.get(format!("{base}/api-prefix")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["apiPrefix"], "api-stage");

    let r = http
        .get(format!("{base}/api-stage/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["ok"], true);

    // 2. Unauthenticated request fails closed (401 + no-store)
    let r = http
        .get(format!("{base}/api-stage/regions"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert!(r
        .headers()
        .get(CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("no-store"));

    // 3. Query-string length guard (>64 key or >256 value -> 400)
    let long_val = "a".repeat(260);
    let r = http
        .get(format!(
            "{base}/api-stage/template-editor/catalog?scope=address&q={long_val}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "Запит задовгий.");

    // 4. Core/Catalog routes (regions, cities, streets, houses, address-group, groups) + 503 ProblemDetails
    let r = http
        .get(format!("{base}/api-stage/regions"))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let regions: Vec<Value> = r.json().await.unwrap();
    assert!(regions.iter().any(|x| x["id"] == "lviv"));

    let r = http
        .get(format!("{base}/api-stage/cities?regionId=kyiv_obl"))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .get(format!(
            "{base}/api-stage/streets?regionId=kyiv_obl&city={}&prefetch=true",
            url::form_urlencoded::byte_serialize("с. Тестове".as_bytes()).collect::<String>()
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let streets: Vec<String> = r.json().await.unwrap();
    assert_eq!(streets[0], ""); // Unnamed regional street preserved first!

    let r = http
        .get(format!(
            "{base}/api-stage/houses?regionId=kyiv&street=PENDING_STREET"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);
    assert_eq!(r.headers().get(RETRY_AFTER).unwrap(), "30");
    assert!(r
        .headers()
        .get(CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("application/problem+json"));
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "collection_pending"
    );

    let r = http
        .get(format!(
            "{base}/api-stage/address-group?regionId=kyiv&street=X&house=1"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["groupKey"], "GPV1.1");

    let r = http
        .get(format!("{base}/api-stage/groups?regionId=kyiv"))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Vec<String>>().await.unwrap(),
        vec!["GPV1.2", "GPV1.10", "GPV2.1", "GPV10.1"]
    );

    // 5. Subscription routes + live ownership 404 (foreign + case-alias + scope mismatch)
    for bad_sub in ["ForeignSub", "ownedsub", "OWNEDSUB"] {
        let r = http
            .get(format!(
                "{base}/api-stage/post-settings?subscriptionId={bad_sub}"
            ))
            .header("X-Telegram-Init-Data", &init_data)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "expected 404 for {bad_sub}");
    }
    // Catalog launch token CANNOT read subscription routes!
    let r = http
        .get(format!(
            "{base}/api-stage/post-settings?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Launch", &catalog_launch)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    let r = http
        .get(format!(
            "{base}/api-stage/post-settings?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Launch", &sub_launch)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap()["settings"]["headerText"],
        "Owner Header"
    );

    let r = http
        .get(format!(
            "{base}/api-stage/schedule-last-change?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .get(format!(
            "{base}/api-stage/schedule-image?subscriptionId=OwnedSub&day=today"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers().get(CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        r.headers().get("x-schedule-subscription-id").unwrap(),
        "OwnedSub"
    );
    assert!(r.headers().contains_key("x-schedule-captured-at-utc"));
    assert!(r.headers().contains_key("x-schedule-source-type"));
    assert_eq!(&r.bytes().await.unwrap()[0..4], b"\x89PNG");

    // 6. Inline submissions: dual-auth required + real SQLite persistence + GET status
    let sub_launch_id = TelegramWebAppLaunchToken::new_launch_id();
    let sub_launch = TelegramWebAppLaunchToken::issue(
        BOT_TOKEN,
        42,
        Some("OwnedSub"),
        now,
        Some(&sub_launch_id),
    )
    .unwrap();
    let sub_body = json!({
        "type": "postAppearanceSettings",
        "launchId": sub_launch_id,
        "launchToken": sub_launch,
        "subscriptionId": "OwnedSub",
        "settings": { "imageTemplateId": "dark" }
    });
    // Missing launch header -> 401
    let r = http
        .post(format!(
            "{base}/api-stage/submissions?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .json(&sub_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    let r = http
        .post(format!(
            "{base}/api-stage/submissions?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .header("X-Telegram-Launch", &sub_launch)
        .json(&sub_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let created_sub: Value = r.json().await.unwrap();
    let launch_id = created_sub["submissionId"].as_str().unwrap().to_string();
    assert_eq!(launch_id, sub_launch_id);

    let r = http
        .get(format!(
            "{base}/api-stage/submissions/{launch_id}?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .header("X-Telegram-Launch", &sub_launch)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "pending");

    // 7. All 8 Template Editor routes + CORS isolation + Grant flow
    let r = http
        .get(format!(
            "{base}/api-stage/template-editor/catalog?scope=region"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    let cat: Value = r.json().await.unwrap();
    assert!(cat["imageTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == "intervals"));

    let r = http
        .post(format!(
            "{base}/api-stage/template-editor-sessions?subscriptionId=OwnedSub"
        ))
        .header("X-Telegram-Init-Data", &init_data)
        .json(&json!({
            "scope": "address",
            "html": VALID_CUSTOM_HTML,
            "filename": "custom.html"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let sess_json: Value = r.json().await.unwrap();
    let draft_token = sess_json["token"].as_str().unwrap().to_string();
    let assistant_token = sess_json["assistantToken"].as_str().unwrap().to_string();

    let r = http
        .get(format!("{base}/api-stage/template-editor/draft"))
        .header("X-Template-Editor-Token", &draft_token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Download token GET & HEAD carry Access-Control-Allow-Origin: https://web.telegram.org
    let r = http
        .get(format!(
            "{base}/api-stage/template-editor/download/{draft_token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "https://web.telegram.org"
    );
    let r = http
        .head(format!(
            "{base}/api-stage/template-editor/download/{draft_token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "https://web.telegram.org"
    );

    let r = http
        .post(format!("{base}/api-stage/template-editor/download"))
        .form(&[("html", VALID_CUSTOM_HTML), ("filename", "../evil.html")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Worker issues live grant -> WebApp opens subscription, applies template, polls status
    let grant = TemplateEditorGrantStore::issue(&state_db, 42, "OwnedSub", now)
        .await
        .unwrap();
    let r = http
        .get(format!("{base}/api-stage/template-editor/subscription"))
        .header("X-Template-Editor-Grant", &grant)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let sub_info: Value = r.json().await.unwrap();
    assert_eq!(sub_info["scope"], "address");
    assert_eq!(sub_info["subscription"]["regionId"], "kyiv");

    let r = http
        .post(format!("{base}/api-stage/template-editor/apply"))
        .header("X-Template-Editor-Grant", &grant)
        .json(&json!({
            "presetId": "custom",
            "html": VALID_CUSTOM_HTML,
            "delivery": "silent"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let apply_id = r.json::<Value>().await.unwrap()["submissionId"]
        .as_str()
        .unwrap()
        .to_string();

    // Verify apply queued into real webapp-submissions.db
    let sub_db = TelegramWebAppSubmissionStore::resolve_database_path(tmp.path()).unwrap();
    assert!(
        TelegramWebAppSubmissionStore::get(&sub_db, 42, &apply_id, now)
            .await
            .unwrap()
            .is_some()
    );

    let r = http
        .get(format!("{base}/api-stage/template-editor/apply/{apply_id}"))
        .header("X-Template-Editor-Grant", &grant)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "pending");

    // 8. GPT Template Assistant endpoints + mutual exclusion of Assistant token & Telegram headers
    let r = http
        .get(format!("{base}/api-stage/template-editor/assistant/status"))
        .header("X-Template-Assistant-Token", &assistant_token)
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    let r = http
        .get(format!("{base}/api-stage/template-editor/assistant/status"))
        .header("X-Template-Assistant-Token", &assistant_token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["authenticated"], true);

    let r = http
        .post(format!("{base}/api-stage/template-editor/assistant"))
        .header("X-Template-Assistant-Token", &assistant_token)
        .json(&json!({
            "prompt": "Зроби темнішим",
            "html": VALID_CUSTOM_HTML,
            "scope": "address"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["totalTokens"], 250);

    // 9. Static wwwroot/ serving & exact no-cache headers vs SPA fallback
    let r = http.get(format!("{base}/index.html")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers().get(CACHE_CONTROL).unwrap(),
        "no-store, no-cache, must-revalidate, max-age=0, proxy-revalidate"
    );
    assert_eq!(r.headers().get(PRAGMA).unwrap(), "no-cache");
    assert_eq!(r.headers().get(EXPIRES).unwrap(), "0");
    assert_eq!(r.headers().get("surrogate-control").unwrap(), "no-store");

    let r = http
        .get(format!("{base}/template-editor.html"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers().get("surrogate-control").unwrap(), "no-store");

    let r = http
        .get(format!("{base}/some-client-spa-route"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r
        .headers()
        .get(CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/html"));

    server_handle.abort();
}

#[tokio::test]
async fn live_axum_rate_limiter_enforces_429_while_exempting_health() {
    let tmp = TempDir::new().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();
    let (addr, _state_db, server_handle) = spawn_live_webapp(
        &tmp,
        now,
        RateLimitConfig {
            enabled: true,
            requests_per_minute: 4,
            upstream_requests_per_minute: 4,
        },
    )
    .await
    .unwrap();
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();
    let init_data = build_signed_init_data(42, now).unwrap();

    assert_eq!(
        http.get(format!("{base}/api-stage/regions"))
            .header("X-Telegram-Init-Data", &init_data)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(format!("{base}/api-stage/regions"))
            .header("X-Telegram-Init-Data", &init_data)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let limited = http
        .get(format!("{base}/api-stage/regions"))
        .header("X-Telegram-Init-Data", &init_data)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().contains_key(RETRY_AFTER));

    // /health is NEVER rate-limited!
    assert_eq!(
        http.get(format!("{base}/api-stage/health"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    server_handle.abort();
}

#[tokio::test]
async fn live_template_editor_apply_end_to_end_completed_by_worker_inbox() {
    // Compile/runtime guard: worker and storage/webapp MUST share the exact "template-editor" scope.
    assert_eq!(BOT_TEMPLATE_EDITOR_SCOPE, "template-editor");
    assert_eq!(BOT_TEMPLATE_EDITOR_SCOPE, TEMPLATE_EDITOR_SUBMISSION_SCOPE);

    let tmp = TempDir::new().unwrap();
    let now = Utc::now();
    let (addr, state_db, server_handle) = spawn_live_webapp(
        &tmp,
        now,
        RateLimitConfig {
            enabled: false,
            requests_per_minute: 200,
            upstream_requests_per_minute: 100,
        },
    )
    .await
    .unwrap();
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // 1. Worker issues a live 24h grant in state.db
    let grant = TemplateEditorGrantStore::issue(&state_db, 42, "OwnedSub", now)
        .await
        .unwrap();

    // 2. Website Template Editor submits custom HTML via POST /{p}/template-editor/apply
    let resp = http
        .post(format!("{base}/api-stage/template-editor/apply"))
        .header("X-Template-Editor-Grant", &grant)
        .json(&json!({
            "presetId": "custom",
            "html": VALID_CUSTOM_HTML,
            "delivery": "quiet"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202);
    let submission_id = resp.json::<Value>().await.unwrap()["submissionId"]
        .as_str()
        .unwrap()
        .to_string();

    let sub_db = TelegramWebAppSubmissionStore::resolve_database_path(tmp.path()).unwrap();
    let queued = TelegramWebAppSubmissionStore::get(&sub_db, 42, &submission_id, Utc::now())
        .await
        .unwrap()
        .expect("enqueued submission row");
    assert_eq!(queued.scope, "template-editor");
    assert_eq!(queued.status, "pending");

    // 3. Worker inbox processor (REAL SQLite adapters on the exact same DataDirectory) processes it
    let local = tokio::task::LocalSet::new();
    let processed = local
        .run_until(async {
            let mut config = BotRuntimeConfig::default();
            config.bot.enabled = true;
            config.bot.bot_token = BOT_TOKEN.to_string();
            config.bot.data_directory = tmp.path().to_string_lossy().into_owned();
            config.bot.state_database_file_name = "telegram-channel-outage-bot-state.db".into();
            config.base_directory = tmp.path().to_path_buf();

            let harness = MockBotHarness::new();
            let ports = BotPorts {
                telegram: harness.telegram.clone(),
                state_store: Arc::new(SqliteBotStateStoreAdapter::new()),
                data_api_store: Arc::new(SqliteDataApiStateStoreAdapter::new()),
                ops_store: Arc::new(SqliteOperationalStoresAdapter::new(true, true)),
                collector: harness.collector.clone(),
                data_api: None,
                renderer: harness.renderer.clone(),
                assistant: harness.assistant.clone(),
            };

            let (mut runtime, _handle) = BotRuntimeState::new();
            runtime.persistent = BotStateSqliteStore::new()
                .try_load_state(&state_db)
                .await
                .unwrap()
                .expect("seeded persistent state");
            let state = Rc::new(RefCell::new(runtime));

            process_pending_webapp_submissions(&state, &ports, &config)
                .await
                .unwrap()
        })
        .await;
    assert_eq!(processed, 1);

    // 4. Website polls GET /{p}/template-editor/apply/{submissionId} -> MUST be "completed" (NOT rejected!)
    let status_resp = http
        .get(format!(
            "{base}/api-stage/template-editor/apply/{submission_id}"
        ))
        .header("X-Template-Editor-Grant", &grant)
        .send()
        .await
        .unwrap();
    assert_eq!(status_resp.status(), 200);
    let status_body: Value = status_resp.json().await.unwrap();
    assert_eq!(
        status_body["status"], "completed",
        "expected completed, got: {status_body}"
    );
    assert!(status_body["message"]
        .as_str()
        .unwrap_or("")
        .contains("Шаблон збережено"));

    // 5. Verify durable state.db updated with the saved custom template
    let reloaded = BotStateSqliteStore::new()
        .try_load_state(&state_db)
        .await
        .unwrap()
        .expect("reloaded state");
    let saved_pa = reloaded.subscriptions["OwnedSub"]
        .post_appearance_settings
        .as_ref()
        .expect("saved post appearance settings");
    assert_eq!(saved_pa.image_template_id, "custom");
    assert!(saved_pa
        .custom_image_template_html
        .as_deref()
        .unwrap_or("")
        .contains("{{schedule}}"));

    server_handle.abort();
}
