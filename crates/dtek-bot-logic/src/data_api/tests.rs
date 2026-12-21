use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use parking_lot::Mutex;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingCutoverState, BotDataApiBootstrapCheckpoint,
    BotDataApiBootstrapPhase, BotDataApiTelegramTransition, ChannelSubscriptionState,
    DayMessageState, DtekAddressLookupDisposition, DtekAddressLookupRequest,
    DtekDataApiBootstrapRequest, DtekDataApiBootstrapResult, DtekDataApiBootstrapStatus,
    DtekDataApiBotMetadata, DtekDataApiBuildingsPage, DtekDataApiCatalogPresence,
    DtekDataApiDataStatus, DtekDataApiImportRequest, DtekDataApiImportResult,
    DtekDataApiImportedSubscription, DtekDataApiReferenceLine, DtekDataApiRegionSchedule,
    DtekDataApiScheduleFallback, DtekDataApiSettlementsPage, DtekDataApiStreetWatch,
    DtekDataApiStreetsPage, DtekDataApiSubscription, DtekDataApiSubscriptionCreate,
    DtekDataApiSubscriptionCreateResult, DtekDataApiSubscriptionUpdate,
    DtekDataApiSubscriptionsPage, DtekDataApiTelegramCompat, DtekDataApiTelegramStatusResult,
    DtekDataApiUser, DtekDataApiUserProfile, SetupSessionState, SourceSyncRegionState,
};
use dtek_core::time::{local_day_epoch, KYIV_TZ};

use crate::data_api::{
    canonical_bootstrap_api_url, canonical_data_api_url, capture_initial_snapshot,
    compute_dispatch_retry_delay, compute_receive_backoff, compute_status_retry_delay_secs,
    data_api_address_matches, data_api_publication_fingerprint, deliver_reference_schedule_notices,
    ensure_first_connection, evaluate_publication_readiness, group_data_api_schedule_batches,
    handle_shared_callback, is_data_api_personal_address, is_data_api_publication_active,
    is_fence_region_healthy, observe_reference_address, publication_button_hint,
    render_shared_addresses_list, resolve_api_cabinet_web_app_url, resolve_data_api_bot_id,
    restore_local_connection_state, run_readiness_loop_tick, selected_line_missing,
    send_api_cabinet, to_legacy_region_snapshot, try_activate_new_publications,
    usable_reference_schedule, uses_data_api, with_address_schedule, BootstrapOutcome,
    BotDataApiStatusWorker, ChangeFeedDispatchOutcome, ChangeFeedHandlers, ChangeFeedPollOutcome,
    ChangeFeedRunner, DataApiRoutingState, IssueConfirmationRequest, ReadinessLoopState,
    ReferenceNoticeObservationOutcome, RegionSnapshotHints, SharedCallbackInput,
    SharedCallbackOutcome, SharedListRequest, SharedManageUiState, StatusWorkerTickParams,
};
use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::change_feed_scope;
use crate::ports::{
    BotRuntimeConfig, DataApiChangeCursor, DataApiChangeHint, DataApiChangeJob, DataApiChangePage,
    DataApiPort, DataApiStateStorePort, InlineButton,
};
use crate::state::BotRuntimeState;
use crate::test_doubles::{MockBotHarness, MockDataApiPort, RecordedTelegramCall};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// ── Test Fixture Builders ────────────────────────────────────────────────────

const TEST_BOT_ID: i64 = 999_001;
const TEST_BASE_URL: &str = "https://power-api.example.invalid";

fn test_now() -> DateTime<Utc> {
    // 2026-06-10 10:00:00 UTC = 13:00 Kyiv (fixed epoch: 1_781_085_600)
    DateTime::<Utc>::from_timestamp(1_781_085_600, 0).unwrap_or_default()
}

fn test_today_epoch() -> i64 {
    local_day_epoch(test_now().with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ)
}

fn test_tomorrow_epoch() -> i64 {
    let today = test_now().with_timezone(&KYIV_TZ).date_naive();
    local_day_epoch(today.succ_opt().unwrap_or(today), KYIV_TZ)
}

fn test_config() -> BotRuntimeConfig {
    let mut cfg = BotRuntimeConfig::default();
    cfg.bot.enabled = true;
    cfg.bot.bot_token = format!("{TEST_BOT_ID}:TEST_TOKEN");
    cfg.bot.region_sources.insert(
        "kyiv".into(),
        "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
    );
    cfg.bot.region_sources.insert(
        "dnipro".into(),
        "https://www.dtek-dnem.com.ua/ua/shutdowns".into(),
    );
    cfg.data_api.enabled = true;
    cfg.data_api.automatic_bootstrap = true;
    cfg.data_api.base_url = TEST_BASE_URL.into();
    cfg.data_api.service_token = "dtek_service_1234567890123456789012345678901234567890123".into();
    cfg.data_api.reference_schedule_notice_cooldown_hours = 24;
    cfg
}

fn registered_checkpoint(bot_id: i64, created_at: DateTime<Utc>) -> BotDataApiBootstrapCheckpoint {
    BotDataApiBootstrapCheckpoint {
        format_version: 1,
        api_base_url: TEST_BASE_URL.into(),
        bot_id,
        bootstrap_id: Uuid::new_v4().hyphenated().to_string(),
        snapshot_hash: "abc123".into(),
        pending_snapshot_json: format!(r#"{{"bot_id":{bot_id},"owners":[]}}"#),
        phase: BotDataApiBootstrapPhase::Registered,
        created_at_utc: created_at,
        registered_at_utc: Some(created_at),
        activated_at_utc: None,
        submission_attempts: 1,
        last_submission_at_utc: Some(created_at),
    }
}

fn make_kyiv_personal_sub(
    id: &str,
    owner: i64,
    created_at: DateTime<Utc>,
) -> ChannelSubscriptionState {
    ChannelSubscriptionState {
        subscription_id: id.into(),
        channel_chat_id: owner.to_string(),
        channel_display_name: "Private".into(),
        owner_user_id: owner,
        region_id: "kyiv".into(),
        city: "Київ".into(),
        street: "вул. Хрещатик".into(),
        house: "1".into(),
        address_label: "Київ, вул. Хрещатик, 1".into(),
        group_key: Some("GPV3.2".into()),
        group_label: Some("Група 3.2".into()),
        last_confirmed_group_key: Some("GPV3.2".into()),
        selected_line_id: "1".into(),
        last_confirmed_line_count: 1,
        enabled: true,
        created_at_utc: created_at,
        updated_at_utc: created_at,
        ..ChannelSubscriptionState::default()
    }
}

fn make_kyiv_api_row(
    sub_id: i64,
    group: &str,
    available: bool,
    stale: bool,
) -> DtekDataApiSubscription {
    let state = json!({
        "address": {
            "source_id": "dtek-kyiv",
            "settlement": "",
            "street": "вул. Хрещатик",
            "building": "1"
        },
        "address_available": available,
        "schedule_applicable": true,
        "schedule_status": { "availability": "available" },
        "lines": [
            { "id": "1", "label": "Лінія 1", "group": group, "group_name": "Група 3.2" }
        ],
        "outage": {}
    });
    DtekDataApiSubscription {
        id: sub_id,
        user_subscription_id: sub_id,
        address_id: Some(format!("addr-{sub_id}")),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "вул. Хрещатик".into(),
        building: "1".into(),
        label: "Дім".into(),
        enabled: true,
        monitoring_active: true,
        state: Some(state),
        is_stale: stale,
        data_status: Some(DtekDataApiDataStatus {
            status: if stale {
                "retained".into()
            } else {
                "current".into()
            },
            ..DtekDataApiDataStatus::default()
        }),
        telegram_compat: Some(DtekDataApiTelegramCompat {
            version: 1,
            verified: true,
            outage_type: None,
        }),
        last_checked_at: Some(test_now().to_rfc3339()),
        ..DtekDataApiSubscription::default()
    }
}

#[test]
fn pending_address_metadata_does_not_fail_the_region_or_cancel_an_emergency() {
    let mut row = make_kyiv_api_row(17, "GPV3.2", true, false);
    row.telegram_compat = None;
    let check = |row: &DtekDataApiSubscription| {
        for lookup in [
            crate::data_api::to_legacy_lookup(row, None, None, 0, false, test_now()),
            crate::publication::data_api_subscription_to_lookup(row, None, None, 0, false),
        ] {
            assert!(!lookup.success && lookup.is_deferred(), "{lookup:?}");
            assert!(lookup.outage_info.is_none());
        }
    };
    check(&row);
    let state = row.state.as_mut().unwrap();
    state["schedule_applicable"] = json!(false);
    state["schedule_status"] = json!({"reason":"emergency_without_hourly_schedule"});
    state["outage"] = json!({"reported":true,"kind":"emergency"});
    check(&row);
}

fn make_24h_hours(outage_hour: Option<u32>) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for h in 1..=24 {
        let state = if outage_hour == Some(h) { "no" } else { "yes" };
        map.insert(h.to_string(), json!(state));
    }
    serde_json::Value::Object(map)
}

fn make_region_schedule(
    source_id: &str,
    group: &str,
    outage_hour: Option<u32>,
    stale: bool,
) -> DtekDataApiRegionSchedule {
    let today = test_today_epoch();
    let hours = make_24h_hours(outage_hour);
    DtekDataApiRegionSchedule {
        source_id: source_id.into(),
        region: "kyiv".into(),
        affiliation: "м. Київ".into(),
        source_url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
        snapshot_id: 42,
        observed_at: test_now().to_rfc3339(),
        is_stale: stale,
        fact: json!({
            "update": "10.06.2026 12:00",
            "data": {
                today.to_string(): {
                    group: hours
                }
            }
        }),
        preset: json!({
            "sch_names": { group: "Група 3.2" }
        }),
        ..DtekDataApiRegionSchedule::default()
    }
}

fn populate_matching_today_day_message(
    sub: &mut ChannelSubscriptionState,
    region: &DtekDataApiRegionSchedule,
    group: &str,
) {
    let today = test_today_epoch();
    let schedule = json!({ "fact": region.fact, "preset": region.preset });
    let cap = if sub.is_all_groups_subscription {
        ScheduleCaptionBuilder::build_all_groups(
            &schedule,
            today,
            None,
            &sub.address_label,
            KYIV_TZ,
            None,
        )
    } else {
        ScheduleCaptionBuilder::build(
            &schedule,
            group,
            today,
            None,
            &sub.address_label,
            sub.group_label.as_deref(),
            None,
            KYIV_TZ,
            None,
        )
    };
    sub.day_messages.insert(
        today.to_string(),
        DayMessageState {
            day_epoch: today,
            message_id: 500,
            content_hash: cap.content_signature,
            notification_hash: cap.schedule_signature,
            schedule_slots_summary: cap.schedule_slots_summary,
            ..DayMessageState::default()
        },
    );
}

// ── Test-only DataApiPort Stub for Rich Bootstrap & Error Scenarios ──────────

struct ProgrammableDataApi {
    inner: MockDataApiPort,
    fail_status_with: Mutex<Option<BotLogicError>>,
    full_bootstrap_submit: AtomicBool,
    fail_bootstrap_submit_status: Mutex<Option<u16>>,
    fail_changes_with: Mutex<Option<BotLogicError>>,
    fail_list_with: Mutex<Option<BotLogicError>>,
}

impl ProgrammableDataApi {
    fn new() -> Self {
        Self {
            inner: MockDataApiPort::default(),
            fail_status_with: Mutex::new(None),
            full_bootstrap_submit: AtomicBool::new(true),
            fail_bootstrap_submit_status: Mutex::new(None),
            fail_changes_with: Mutex::new(None),
            fail_list_with: Mutex::new(None),
        }
    }
}

#[async_trait]
impl DataApiPort for ProgrammableDataApi {
    async fn get_bot_metadata(&self) -> BotResult<DtekDataApiBotMetadata> {
        self.inner.get_bot_metadata().await
    }
    async fn get_bootstrap(&self) -> BotResult<DtekDataApiBootstrapStatus> {
        self.inner.get_bootstrap().await
    }
    async fn submit_bootstrap(
        &self,
        request: &DtekDataApiBootstrapRequest,
    ) -> BotResult<DtekDataApiBootstrapStatus> {
        if let Some(code) = *self.fail_bootstrap_submit_status.lock() {
            return Err(BotLogicError::DataApi {
                classification: "conflict".into(),
                status_code: Some(code),
                retry_after_secs: None,
                message: "rejected".into(),
            });
        }
        if !self.full_bootstrap_submit.load(Ordering::SeqCst) {
            return self.inner.submit_bootstrap(request).await;
        }
        let mut next_sub_id = 1000i64;
        let mut owners = Vec::new();
        let mut total_addrs = 0i32;
        let mut total_bindings = 0i32;
        for o in &request.owners {
            let mut subs = Vec::new();
            for a in &o.addresses {
                next_sub_id += 1;
                total_addrs += 1;
                total_bindings += a.external_ids.len() as i32;
                subs.push(DtekDataApiImportedSubscription {
                    external_ids: a.external_ids.clone(),
                    source_id: a.source_id.clone(),
                    settlement: a.settlement.clone(),
                    street: a.street.clone(),
                    building: a.building.clone(),
                    label: a.label.clone(),
                    enabled: a.enabled,
                    user_subscription_id: Some(next_sub_id),
                    address_id: Some(format!("addr-{next_sub_id}")),
                    action: "create".into(),
                    catalog_presence: Some(DtekDataApiCatalogPresence {
                        status: "present".into(),
                    }),
                });
            }
            owners.push(DtekDataApiImportResult {
                telegram_id: o.telegram_id,
                user_id: Some(o.telegram_id),
                dry_run: false,
                can_apply: true,
                address_limit: 5,
                existing_address_count: 0,
                resulting_address_count: subs.len() as i32,
                issues: Vec::new(),
                subscriptions: subs,
            });
        }
        let status = DtekDataApiBootstrapStatus {
            completed: true,
            bot_id: Some(request.bot_id),
            bootstrap_id: Some(request.bootstrap_id.clone()),
            result: Some(DtekDataApiBootstrapResult {
                owners_count: owners.len() as i32,
                personal_addresses_count: total_addrs,
                legacy_bindings_count: total_bindings,
                limits_increased_count: 0,
                owners,
            }),
        };
        *self.inner.bootstrap_status.lock() = status.clone();
        Ok(status)
    }
    async fn get_user(&self, telegram_id: i64) -> BotResult<DtekDataApiUser> {
        self.inner.get_user(telegram_id).await
    }
    async fn ensure_user(
        &self,
        telegram_id: i64,
        profile: Option<&DtekDataApiUserProfile>,
    ) -> BotResult<DtekDataApiUser> {
        self.inner.ensure_user(telegram_id, profile).await
    }
    async fn get_subscriptions(
        &self,
        telegram_id: i64,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSubscriptionsPage> {
        if let Some(err) = self.fail_list_with.lock().take() {
            return Err(err);
        }
        self.inner
            .get_subscriptions(telegram_id, offset, limit)
            .await
    }
    async fn get_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
    ) -> BotResult<DtekDataApiSubscription> {
        self.inner
            .get_subscription(telegram_id, subscription_id)
            .await
    }
    async fn create_subscription(
        &self,
        telegram_id: i64,
        request: &DtekDataApiSubscriptionCreate,
    ) -> BotResult<DtekDataApiSubscriptionCreateResult> {
        self.inner.create_subscription(telegram_id, request).await
    }
    async fn update_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        request: &DtekDataApiSubscriptionUpdate,
    ) -> BotResult<DtekDataApiSubscription> {
        self.inner
            .update_subscription(telegram_id, subscription_id, request)
            .await
    }
    async fn delete_subscription(&self, telegram_id: i64, subscription_id: i64) -> BotResult<()> {
        self.inner
            .delete_subscription(telegram_id, subscription_id)
            .await
    }
    async fn import_subscriptions(
        &self,
        telegram_id: i64,
        request: &DtekDataApiImportRequest,
    ) -> BotResult<DtekDataApiImportResult> {
        self.inner.import_subscriptions(telegram_id, request).await
    }
    async fn report_telegram_status(
        &self,
        telegram_id: i64,
        blocked: bool,
    ) -> BotResult<DtekDataApiTelegramStatusResult> {
        if let Some(err) = self.fail_status_with.lock().take() {
            return Err(err);
        }
        self.inner
            .report_telegram_status(telegram_id, blocked)
            .await
    }
    async fn get_region(&self, source_id: &str) -> BotResult<DtekDataApiRegionSchedule> {
        self.inner.get_region(source_id).await
    }
    async fn get_settlements(
        &self,
        source_id: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiSettlementsPage> {
        self.inner
            .get_settlements(source_id, query, offset, limit)
            .await
    }
    async fn get_streets(
        &self,
        source_id: &str,
        settlement: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiStreetsPage> {
        self.inner
            .get_streets(source_id, settlement, query, offset, limit)
            .await
    }
    async fn get_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        query: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> BotResult<DtekDataApiBuildingsPage> {
        self.inner
            .get_buildings(source_id, settlement, street, query, offset, limit)
            .await
    }
    async fn create_street_watch(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> BotResult<DtekDataApiStreetWatch> {
        self.inner
            .create_street_watch(source_id, settlement, street)
            .await
    }
    async fn get_telegram_changes(
        &self,
        cursor: Option<&DataApiChangeCursor>,
    ) -> BotResult<DataApiChangePage> {
        if let Some(err) = self.fail_changes_with.lock().take() {
            return Err(err);
        }
        self.inner.get_telegram_changes(cursor).await
    }
}

// ── 1. Routing & Helpers Tests ───────────────────────────────────────────────

#[tokio::test]
async fn routing_urls_predicates_batches_and_restore() -> TestResult {
    assert_eq!(
        canonical_data_api_url("https://power-api.example.invalid/?foo=1#bar")?,
        "https://power-api.example.invalid"
    );
    assert!(canonical_bootstrap_api_url("http://insecure.local").is_err());
    assert!(canonical_bootstrap_api_url("https://user:pass@power-api.example.invalid").is_err());
    assert_eq!(resolve_data_api_bot_id(None, "123456:ABC"), 123456);
    assert_eq!(resolve_data_api_bot_id(Some(777), "123456:ABC"), 777);

    let cfg = test_config();
    let now = test_now();
    let cp = registered_checkpoint(TEST_BOT_ID, now - ChronoDuration::hours(2));

    let sub_personal_1 = make_kyiv_personal_sub("S1", 101, now - ChronoDuration::hours(3));
    let sub_personal_2 = make_kyiv_personal_sub("S2", 102, now - ChronoDuration::hours(3));
    let mut sub_regional = ChannelSubscriptionState {
        subscription_id: "S3".into(),
        owner_user_id: 103,
        region_id: "kyiv".into(),
        manual_group_key: Some("GPV1.1".into()),
        created_at_utc: now - ChronoDuration::hours(3),
        ..ChannelSubscriptionState::default()
    };
    let sub_oe = ChannelSubscriptionState {
        subscription_id: "S4".into(),
        owner_user_id: 104,
        region_id: "lviv".into(),
        manual_group_key: Some("GPV1.1".into()),
        created_at_utc: now - ChronoDuration::hours(3),
        ..ChannelSubscriptionState::default()
    };

    let binding_1 = BotDataApiBinding {
        bot_id: TEST_BOT_ID,
        legacy_subscription_id: "S1".into(),
        telegram_user_id: 101,
        user_subscription_id: 501,
        address_id: Some("a-501".into()),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "вул. Хрещатик".into(),
        building: "1".into(),
        last_synchronized_at_utc: now,
        mapping_generation: "gen-1".into(),
    };
    let cutover_1 = BotDataApiBindingCutoverState {
        api_base_url: TEST_BASE_URL.into(),
        binding: binding_1.clone(),
        configuration_fingerprint: data_api_publication_fingerprint(&sub_personal_1),
        ready: true,
        reason: "ready".into(),
        parity: Default::default(),
        last_checked_at_utc: now,
        activated_at_utc: Some(now),
    };

    let harness = MockBotHarness::new();
    let db = PathBuf::from("state.db");
    harness.data_api_store.save_bootstrap(&db, &cp).await?;
    harness
        .data_api_store
        .save_bindings(&db, std::slice::from_ref(&binding_1))
        .await?;
    harness.data_api_store.cutovers.lock().push(cutover_1);
    harness
        .data_api_store
        .save_regional_activation(
            &db,
            TEST_BASE_URL,
            TEST_BOT_ID,
            "S3",
            &data_api_publication_fingerprint(&sub_regional),
        )
        .await?;

    let (mut runtime, handle) = BotRuntimeState::new();
    let routing = restore_local_connection_state(
        &db,
        &cfg,
        TEST_BOT_ID,
        harness.data_api_store.as_ref(),
        Some(&handle),
    )
    .await?;
    runtime.drain_commands();

    assert_eq!(
        runtime.data_api_checkpoint.as_ref().map(|c| c.bot_id),
        Some(TEST_BOT_ID)
    );
    assert!(runtime.data_api_saved_bindings.contains_key("S1"));
    assert!(runtime.data_api_binding_cutovers.contains_key("S1"));
    assert!(runtime.data_api_regional_activations.contains_key("S3"));

    assert!(uses_data_api(&cfg, &routing, "kyiv"));
    assert!(uses_data_api(&cfg, &routing, "lviv"));
    assert!(!uses_data_api(&cfg, &routing, "mykolaiv_obl"));
    assert!(is_data_api_personal_address(
        &cfg,
        &routing,
        &sub_personal_1
    ));
    assert!(!is_data_api_personal_address(&cfg, &routing, &sub_regional));
    assert!(data_api_address_matches(
        &sub_personal_1,
        &make_kyiv_api_row(501, "GPV3.2", true, false)
    ));

    // Active routing checks
    assert!(is_data_api_publication_active(&cfg, &routing, &sub_oe, now));
    assert!(is_data_api_publication_active(
        &cfg,
        &routing,
        &sub_personal_1,
        now
    ));
    assert!(!is_data_api_publication_active(
        &cfg,
        &routing,
        &sub_personal_2,
        now
    ));
    assert!(is_data_api_publication_active(
        &cfg,
        &routing,
        &sub_regional,
        now
    ));

    // Mutating manual group invalidates regional activation fingerprint
    sub_regional.manual_group_key = Some("GPV2.1".into());
    assert!(!is_data_api_publication_active(
        &cfg,
        &routing,
        &sub_regional,
        now
    ));
    sub_regional.manual_group_key = Some("GPV1.1".into());

    // Batch isolation: active personal address isolated from shared regional batch & legacy batch
    let mut sub_reg_2 = sub_regional.clone();
    sub_reg_2.subscription_id = "S5".into();
    let mut routing_for_batches = routing.clone();
    routing_for_batches
        .regional_activations
        .insert("S5".into(), data_api_publication_fingerprint(&sub_reg_2));
    let batches = group_data_api_schedule_batches(
        &cfg,
        &routing_for_batches,
        &[sub_personal_1, sub_personal_2, sub_regional, sub_reg_2],
        now,
    );
    assert_eq!(batches.len(), 3);
    assert_eq!(
        batches
            .first()
            .and_then(|b| b.subscriptions.first())
            .map(|s| (b_use_api(&batches, 0), s.subscription_id.as_str())),
        Some((true, "S1"))
    );
    assert_eq!(
        batches.get(1).map(|b| (b.use_api, b.subscriptions.len())),
        Some((true, 2))
    );
    assert_eq!(
        batches
            .get(2)
            .and_then(|b| b.subscriptions.first())
            .map(|s| (b_use_api(&batches, 2), s.subscription_id.as_str())),
        Some((false, "S2"))
    );
    Ok(())
}

fn b_use_api(batches: &[crate::data_api::DataApiScheduleBatch], idx: usize) -> bool {
    batches.get(idx).is_some_and(|b| b.use_api)
}

// ── 2. Automatic Bootstrap & Mismatch Guard Tests ────────────────────────────

#[tokio::test]
async fn bootstrap_creates_submits_persists_and_guards_remote_mismatch() -> TestResult {
    let harness = MockBotHarness::new();
    let api = ProgrammableDataApi::new();
    let cfg = test_config();
    let now = test_now();
    let db = PathBuf::from("state.db");

    let (mut runtime, handle) = BotRuntimeState::new();
    let sub1 = make_kyiv_personal_sub("S_ALPHA", 200, now - ChronoDuration::hours(1));
    let mut sub2 = make_kyiv_personal_sub("S_BETA", 200, now - ChronoDuration::hours(1));
    sub2.channel_chat_id = "-100999".into();
    let sub_reg = ChannelSubscriptionState {
        subscription_id: "S_REG".into(),
        owner_user_id: 201,
        region_id: "kyiv".into(),
        is_all_groups_subscription: true,
        ..ChannelSubscriptionState::default()
    };
    runtime
        .persistent
        .subscriptions
        .insert("S_ALPHA".into(), sub1.clone());
    runtime
        .persistent
        .subscriptions
        .insert("S_BETA".into(), sub2.clone());
    runtime
        .persistent
        .subscriptions
        .insert("S_REG".into(), sub_reg.clone());
    runtime.publish_snapshot();

    // Verify deterministic snapshot capture
    let snap = capture_initial_snapshot(TEST_BOT_ID, &[sub2, sub1, sub_reg])?;
    assert_eq!(snap.owners.len(), 1);
    let first_owner = snap.owners.first().ok_or("missing owner")?;
    let first_addr = first_owner.addresses.first().ok_or("missing address")?;
    assert_eq!(first_owner.addresses.len(), 1);
    assert_eq!(first_addr.settlement, "");
    assert_eq!(first_addr.external_ids, vec!["S_ALPHA", "S_BETA"]);

    // 1. Fresh automatic bootstrap registers checkpoint, saves bindings, and updates BotRuntimeState
    let outcome = ensure_first_connection(
        &db,
        &cfg,
        &api,
        harness.data_api_store.as_ref(),
        &handle,
        TEST_BOT_ID,
        now,
    )
    .await?;
    assert_eq!(
        outcome,
        BootstrapOutcome::Ready {
            phase: BotDataApiBootstrapPhase::Registered,
            owners_count: 1,
            addresses_count: 1,
            bindings_count: 2,
        }
    );
    runtime.drain_commands();
    assert_eq!(
        runtime.data_api_checkpoint.as_ref().map(|c| c.phase),
        Some(BotDataApiBootstrapPhase::Registered)
    );
    assert_eq!(runtime.data_api_saved_bindings.len(), 2);

    // 2. Remote bot_id / bootstrap_id mismatch guard MUST fail cleanly
    api.inner.bootstrap_status.lock().bot_id = Some(TEST_BOT_ID + 1);
    let mismatch = ensure_first_connection(
        &db,
        &cfg,
        &api,
        harness.data_api_store.as_ref(),
        &handle,
        TEST_BOT_ID,
        now,
    )
    .await;
    assert!(matches!(
        mismatch,
        Err(BotLogicError::DataApi { ref classification, .. }) if classification == "bootstrap_identity_mismatch"
    ));

    // 3. Remote already completed without local checkpoint -> warns and preserves legacy
    let fresh_store = MockBotHarness::new().data_api_store;
    let remote_exists = ensure_first_connection(
        &db,
        &cfg,
        &api,
        fresh_store.as_ref(),
        &handle,
        TEST_BOT_ID,
        now,
    )
    .await?;
    assert_eq!(
        remote_exists,
        BootstrapOutcome::RemoteAlreadyCompletedWithoutLocalCheckpoint
    );
    assert!(remote_exists.allows_updates());

    // 4. First-attempt 409 conflict rejection -> BootstrapOutcome::Rejected
    let api_reject = ProgrammableDataApi::new();
    *api_reject.fail_bootstrap_submit_status.lock() = Some(409);
    let reject_store = MockBotHarness::new().data_api_store;
    let rejected = ensure_first_connection(
        &db,
        &cfg,
        &api_reject,
        reject_store.as_ref(),
        &handle,
        TEST_BOT_ID,
        now,
    )
    .await?;
    assert!(matches!(rejected, BootstrapOutcome::Rejected { .. }));
    Ok(())
}

// ── 3. Readiness Parity Matrix, Adapter, New Pub Activation & Loop Tick ──────

#[test]
fn readiness_checks_only_the_published_regional_groups() {
    let now = test_now();
    let routing = DataApiRoutingState {
        bot_id: TEST_BOT_ID,
        checkpoint: Some(registered_checkpoint(
            TEST_BOT_ID,
            now - ChronoDuration::hours(2),
        )),
        ..Default::default()
    };
    let mut sub = make_kyiv_personal_sub("region", 42, now - ChronoDuration::hours(3));
    sub.is_all_groups_subscription = true;
    sub.post_appearance_settings = Some(dtek_core::models::PostAppearanceSettings {
        selected_group_keys: vec!["GPV3.2".into()],
        ..Default::default()
    });
    let mut region = make_region_schedule("dtek-kyiv", "GPV3.2", Some(17), false);
    populate_matching_today_day_message(&mut sub, &region, "GPV3.2");
    let today = test_today_epoch().to_string();
    region.fact["data"][&today]["GPV1.1"] = make_24h_hours(Some(15));
    region.preset["sch_names"]["GPV1.1"] = json!("Група 1.1");
    let check = |region: &DtekDataApiRegionSchedule| {
        evaluate_publication_readiness(&sub, region, None, &test_config(), &routing, None, now)
    };
    let result = check(&region);
    assert!(result.ready, "{}", result.reason);
    region.fact["data"][&today]["GPV3.2"] = make_24h_hours(Some(19));
    assert!(!check(&region).ready);
}

#[test]
fn readiness_parity_matrix_covers_all_reason_codes() {
    let cfg = test_config();
    let now = test_now();
    let cp = registered_checkpoint(TEST_BOT_ID, now - ChronoDuration::hours(2));
    let routing = DataApiRoutingState {
        bot_id: TEST_BOT_ID,
        checkpoint: Some(cp),
        ..DataApiRoutingState::default()
    };

    let region = make_region_schedule("dtek-kyiv", "GPV3.2", Some(10), false);
    let personal = make_kyiv_api_row(10, "GPV3.2", true, false);

    // ready
    let mut sub = make_kyiv_personal_sub("S1", 42, now - ChronoDuration::hours(3));
    populate_matching_today_day_message(&mut sub, &region, "GPV3.2");
    let res =
        evaluate_publication_readiness(&sub, &region, Some(&personal), &cfg, &routing, None, now);
    assert!(res.ready);
    assert_eq!(res.reason, "ready");
    assert_eq!(res.parity.group_matched, Some(true));
    assert_eq!(res.parity.today_matched, Some(true));

    // region_mismatch & region_stale
    let wrong_region = make_region_schedule("dtek-dnipro", "GPV3.2", Some(10), false);
    assert_eq!(
        evaluate_publication_readiness(
            &sub,
            &wrong_region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "region_mismatch"
    );
    let stale_region = make_region_schedule("dtek-kyiv", "GPV3.2", Some(10), true);
    assert_eq!(
        evaluate_publication_readiness(
            &sub,
            &stale_region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "region_stale"
    );

    // personal_unavailable, personal_paused, address_mismatch
    assert_eq!(
        evaluate_publication_readiness(&sub, &region, None, &cfg, &routing, None, now).reason,
        "personal_unavailable"
    );
    let mut paused_row = personal.clone();
    paused_row.enabled = false;
    assert_eq!(
        evaluate_publication_readiness(&sub, &region, Some(&paused_row), &cfg, &routing, None, now)
            .reason,
        "personal_paused"
    );
    let mut wrong_addr_row = personal.clone();
    wrong_addr_row.building = "99".into();
    assert_eq!(
        evaluate_publication_readiness(
            &sub,
            &region,
            Some(&wrong_addr_row),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "address_mismatch"
    );

    // address_retained, address_waiting, reference_only (when no saved group fallback)
    let mut sub_no_saved_group = sub.clone();
    sub_no_saved_group.group_key = None;
    sub_no_saved_group.last_confirmed_group_key = None;
    let mut retained_row = make_kyiv_api_row(10, "GPV3.2", true, true);
    retained_row.telegram_compat = None;
    assert_eq!(
        evaluate_publication_readiness(
            &sub_no_saved_group,
            &region,
            Some(&retained_row),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "address_retained"
    );
    let waiting_row = make_kyiv_api_row(10, "GPV3.2", false, false);
    assert_eq!(
        evaluate_publication_readiness(
            &sub_no_saved_group,
            &region,
            Some(&waiting_row),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "address_waiting"
    );
    let mut ref_only_waiting = waiting_row.clone();
    ref_only_waiting.schedule_fallback = Some(DtekDataApiScheduleFallback {
        status: "unavailable".into(),
        ..DtekDataApiScheduleFallback::default()
    });
    assert_eq!(
        evaluate_publication_readiness(
            &sub_no_saved_group,
            &region,
            Some(&ref_only_waiting),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "reference_only"
    );

    // emergency_without_schedule
    let mut emergency_row = personal.clone();
    emergency_row.state = Some(json!({
        "address": { "source_id": "dtek-kyiv", "settlement": "", "street": "вул. Хрещатик", "building": "1" },
        "address_available": true,
        "schedule_applicable": false,
        "schedule_status": { "reason": "emergency_without_hourly_schedule" },
        "lines": [],
        "outage": {}
    }));
    assert_eq!(
        evaluate_publication_readiness(
            &sub,
            &region,
            Some(&emergency_row),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "emergency_without_schedule"
    );

    // address_incompatible (two lines, different groups, no preferred group/line)
    let mut multi_group_row = personal.clone();
    multi_group_row.state = Some(json!({
        "address": { "source_id": "dtek-kyiv", "settlement": "", "street": "вул. Хрещатик", "building": "1" },
        "address_available": true,
        "schedule_applicable": true,
        "schedule_status": { "availability": "available" },
        "lines": [
            { "id": "1", "group": "GPV1.1" },
            { "id": "2", "group": "GPV2.2" }
        ],
        "outage": {}
    }));
    let mut sub_no_line = sub_no_saved_group.clone();
    sub_no_line.selected_line_id.clear();
    assert_eq!(
        evaluate_publication_readiness(
            &sub_no_line,
            &region,
            Some(&multi_group_row),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "address_incompatible"
    );

    // group_mismatch & outage_mismatch & group_missing
    let wrong_group_row = make_kyiv_api_row(10, "GPV1.1", true, false);
    let gm = evaluate_publication_readiness(
        &sub,
        &region,
        Some(&wrong_group_row),
        &cfg,
        &routing,
        None,
        now,
    );
    assert_eq!(gm.reason, "group_mismatch");
    assert_eq!(gm.parity.group_matched, Some(false));

    let mut outage_row = personal.clone();
    outage_row.state = Some(json!({
        "address": { "source_id": "dtek-kyiv", "settlement": "", "street": "вул. Хрещатик", "building": "1" },
        "address_available": true,
        "schedule_applicable": true,
        "schedule_status": { "availability": "available" },
        "lines": [{ "id": "1", "group": "GPV3.2" }],
        "outage": { "sub_type": "Екстрені відключення", "start_text": "10:00", "end_text": "15:00" }
    }));
    let om =
        evaluate_publication_readiness(&sub, &region, Some(&outage_row), &cfg, &routing, None, now);
    assert_eq!(om.reason, "outage_mismatch");
    assert_eq!(om.parity.outage_matched, Some(false));

    let group_missing_sub = ChannelSubscriptionState {
        subscription_id: "S_NO_GRP".into(),
        owner_user_id: 42,
        region_id: "kyiv".into(),
        ..ChannelSubscriptionState::default()
    };
    assert_eq!(
        evaluate_publication_readiness(
            &group_missing_sub,
            &region,
            None,
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "group_missing"
    );

    // schedule_days_missing & day_coverage_mismatch
    let empty_region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".into(),
        fact: json!({ "data": {} }),
        preset: json!({}),
        ..region.clone()
    };
    let mut sub_no_days = sub.clone();
    sub_no_days.day_messages.clear();
    assert_eq!(
        evaluate_publication_readiness(
            &sub_no_days,
            &empty_region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "schedule_days_missing"
    );
    assert_eq!(
        evaluate_publication_readiness(
            &sub,
            &empty_region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "day_coverage_mismatch"
    );

    // legacy_sync_error & legacy_source_recovered
    let mut sub_err = sub.clone();
    sub_err.last_sync_error = Some("Telegram: chat not found".into());
    assert_eq!(
        evaluate_publication_readiness(
            &sub_err,
            &region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "legacy_sync_error"
    );

    let mut sub_source_err = sub.clone();
    sub_source_err.last_sync_error = Some("source-unavailable: timeout".into());
    sub_source_err.day_messages.clear();
    let recovered = evaluate_publication_readiness(
        &sub_source_err,
        &region,
        Some(&personal),
        &cfg,
        &routing,
        None,
        now,
    );
    assert!(recovered.ready);
    assert_eq!(recovered.reason, "legacy_source_recovered");

    // reference_schedule
    let ref_res = evaluate_publication_readiness(
        &sub,
        &region,
        Some(&waiting_row),
        &cfg,
        &routing,
        None,
        now,
    );
    assert!(ref_res.ready);
    assert_eq!(ref_res.reason, "reference_schedule");

    // publication_pending & publication_mismatch
    let mut sub_pending = sub.clone();
    for day in sub_pending.day_messages.values_mut() {
        day.pending_publish_operation_key = Some("op-1".into());
    }
    assert_eq!(
        evaluate_publication_readiness(
            &sub_pending,
            &region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "publication_pending"
    );

    let mut sub_mismatch = sub.clone();
    for day in sub_mismatch.day_messages.values_mut() {
        day.notification_hash = "wrong-hash".into();
        day.schedule_slots_summary = "відключення: 01:00-02:00".into();
    }
    assert_eq!(
        evaluate_publication_readiness(
            &sub_mismatch,
            &region,
            Some(&personal),
            &cfg,
            &routing,
            None,
            now
        )
        .reason,
        "publication_mismatch"
    );

    // no_outages_notice_pending
    let mut cfg_skip = cfg.clone();
    cfg_skip.bot.skip_publish_when_no_outages = true;
    let today = test_today_epoch();
    let tomorrow = test_tomorrow_epoch();
    let region_two_days = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".into(),
        fact: json!({
            "update": "10.06.2026 12:00",
            "data": {
                today.to_string(): { "GPV3.2": make_24h_hours(Some(10)) },
                tomorrow.to_string(): {
                    "GPV3.2": make_24h_hours(None),
                    "GPV1.1": make_24h_hours(Some(12))
                }
            }
        }),
        preset: json!({}),
        ..region
    };
    let no_outage_res = evaluate_publication_readiness(
        &sub,
        &region_two_days,
        Some(&personal),
        &cfg_skip,
        &routing,
        None,
        now,
    );
    assert!(!no_outage_res.ready);
    assert_eq!(no_outage_res.reason, "no_outages_notice_pending");
}

#[tokio::test]
async fn address_sync_waits_for_each_reason_and_removes_warning_on_recovery() -> TestResult {
    use crate::ports::SendLane;
    use crate::publication::{sync_subscription_batch, ChatCooldownTracker, PublishContext};

    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = test_config();
    cfg.data_api.automatic_bootstrap = false;
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(TEST_BOT_ID);
    let now = test_now();
    let sub = make_kyiv_personal_sub("wait", 77, now);
    runtime.persistent.subscriptions.insert("wait".into(), sub);
    runtime.publish_snapshot();
    let row = make_kyiv_api_row(17, "GPV3.2", true, false);
    harness.data_api_store.bindings.lock().insert(
        "wait".into(),
        BotDataApiBinding {
            bot_id: TEST_BOT_ID,
            legacy_subscription_id: "wait".into(),
            telegram_user_id: 77,
            user_subscription_id: 17,
            address_id: row.address_id.clone(),
            source_id: row.source_id.clone(),
            settlement: row.settlement.clone(),
            street: row.street.clone(),
            building: row.building.clone(),
            last_synchronized_at_utc: now,
            mapping_generation: "g".into(),
        },
    );
    let cooldowns = ChatCooldownTracker::new();
    let region = make_region_schedule("dtek-kyiv", "GPV3.2", Some(18), false);
    harness
        .data_api
        .regions
        .lock()
        .insert("dtek-kyiv".into(), region);
    for (second, issue, edits) in [
        (0, "ok", 0),
        (1, "stale", 0),
        (26, "ok", 0),
        (60, "stale", 0),
        // The batch adds real elapsed processing time to its clock. Straddle
        // each boundary by a second here, and test equality on the pure timer.
        (1859, "stale", 0),
        (1861, "stale", 1),
        (1862, "ok", 2),
        (1900, "missing", 2),
        (2199, "missing", 2),
        (2201, "missing", 3),
        (2202, "ok", 4),
        (2300, "queue", 4),
        (4101, "paused_queue", 4),
        (6200, "queue", 4),
        (8200, "paused_queue", 4),
        (10400, "queue", 4),
        (12500, "paused_queue", 4),
        (13099, "queue", 4),
        (13101, "paused_queue", 5),
        (13102, "ok", 6),
        (13200, "direct", 6),
        (15001, "direct", 7),
        (15002, "ok", 8),
    ] {
        let mut address = row.clone();
        if issue == "stale" {
            address = make_kyiv_api_row(17, "GPV3.2", true, true);
        } else if matches!(issue, "queue" | "paused_queue" | "direct") {
            address = make_kyiv_api_row(17, "GPV3.2", true, true);
            let status = address.data_status.as_mut().unwrap();
            status.check_deferred = (issue != "direct").then_some(true);
            status.reason_code = Some(if issue == "queue" { "provider_queue" } else { "provider_backoff" }.into());
        } else if issue == "missing" {
            let state = address.state.as_mut().unwrap();
            state["schedule_status"] =
                json!({"availability":"unknown","reason":"group_not_reported"});
            state["lines"][0]["group"] = json!(null);
        }
        harness
            .data_api
            .subscriptions
            .lock()
            .insert(77, vec![address]);
        let ctx = PublishContext::new(
            &ports,
            &handle,
            &cfg,
            &cooldowns,
            SendLane::Background,
            now + ChronoDuration::seconds(second),
        );
        let enabled = handle.enabled_subscriptions_snapshot();
        let report = sync_subscription_batch(&ctx, &enabled, &enabled, false, true).await?;
        assert_eq!(report.failed, 0);
        runtime.drain_commands();
        let calls = harness.telegram.recorded_calls();
        let captions: Vec<_> = calls
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::EditMessageCaption { caption, .. } => Some(caption),
                _ => None,
            })
            .collect();
        assert_eq!(captions.len(), edits, "second {second}");
        assert_eq!(
            calls
                .iter()
                .filter(|c| matches!(c, RecordedTelegramCall::SendPhoto { .. }))
                .count(),
            1
        );
        if second == 1861 {
            assert!(captions[0].contains("Не вдалося оновити дані адреси"));
        }
        if second == 13101 {
            assert!(captions[4].contains("Адреса ще в черзі на перевірку"));
        }
        if second == 15001 {
            assert!(captions[6].contains("Не вдалося оновити дані адреси"));
        }
        if second == 2201 {
            assert!(captions[2].contains("Оператор не вказав групу"));
        }
    }
    Ok(())
}

#[test]
fn missing_group_requires_a_fresh_response_for_the_selected_line() {
    let mut row = make_kyiv_api_row(7, "GPV3.2", true, false);
    let missing =
        |row: &DtekDataApiSubscription| super::adapter::explicitly_missing_group(row, Some("1"));
    let state = row.state.as_mut().unwrap();
    state["schedule_status"] = json!({"availability":"unknown","reason":"group_not_reported"});
    state["lines"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"2","group":null}));
    assert!(!missing(&row));
    row.state.as_mut().unwrap()["lines"][0]["group"] = json!(null);
    assert!(missing(&row));
    row.is_stale = true;
    assert!(!missing(&row));
    row.is_stale = false;
    row.data_status.as_mut().unwrap().status = "retained".into();
    assert!(!missing(&row));
}

#[test]
fn reference_marker_is_personal_and_survives_provider_group_names() -> TestResult {
    let region = make_region_schedule("dtek-kyiv", "GPV3.2", None, false);
    let row = make_kyiv_api_row(10, "GPV3.2", true, true);
    let requests = [DtekAddressLookupRequest {
        subscription_key: "S1".into(),
        city: row.settlement.clone(),
        street: row.street.clone(),
        house: row.building.clone(),
    }];
    let snapshot = to_legacy_region_snapshot(
        "kyiv",
        &region,
        &requests,
        &HashMap::from([("S1".to_string(), row)]),
        &RegionSnapshotHints {
            include_reference_schedules: true,
            ..Default::default()
        },
        test_now(),
    );
    let root: serde_json::Value = serde_json::from_str(&snapshot.schedule_json)?;
    let source: serde_json::Value = serde_json::from_str(
        snapshot
            .source_schedule_json
            .as_deref()
            .ok_or("missing source schedule")?,
    )?;
    assert_eq!(root["referenceOnly"], true);
    assert!(source.get("referenceOnly").is_none());
    let caption = ScheduleCaptionBuilder::build(
        &root,
        "GPV3.2",
        test_today_epoch(),
        None,
        "",
        None,
        None,
        KYIV_TZ,
        None,
    );
    assert!(caption.reference_only);
    assert!(caption.caption.contains("ℹ️ Орієнтовний графік групи"));
    assert!(!caption.confirms_no_outages());
    Ok(())
}

#[test]
fn adapter_merges_per_address_day_schedule_and_builds_region_snapshot() {
    let now = test_now();
    let today = test_today_epoch();
    let today_str = now.with_timezone(&KYIV_TZ).format("%Y-%m-%d").to_string();

    let empty_region = DtekDataApiRegionSchedule {
        source_id: "dtek-kyiv".into(),
        region: "kyiv".into(),
        affiliation: "м. Київ".into(),
        snapshot_id: 77,
        observed_at: now.to_rfc3339(),
        fact: json!({ "data": {} }),
        preset: json!({}),
        ..DtekDataApiRegionSchedule::default()
    };

    let mut personal = make_kyiv_api_row(10, "GPV3.2", true, false);
    personal.state = Some(json!({
        "address": { "source_id": "dtek-kyiv", "settlement": "", "street": "вул. Хрещатик", "building": "1" },
        "address_available": true,
        "schedule_applicable": true,
        "schedule_status": { "availability": "available" },
        "lines": [{
            "id": "1",
            "group": "GPV3.2",
            "schedule": {
                "context_only": false,
                "days": {
                    today.to_string(): {
                        "date": today_str,
                        "hours": make_24h_hours(Some(14))
                    }
                }
            }
        }],
        "outage": {}
    }));

    let lookup =
        crate::data_api::to_legacy_lookup(&personal, Some("GPV3.2"), Some("1"), 1, false, now);
    assert!(lookup.success);
    let merged = with_address_schedule(&empty_region, &personal, &lookup, now);
    // Merging house-level facts clears original snapshot_id and populates fact.data[today]["GPV3.2"]
    assert_eq!(merged.snapshot_id, 0);
    assert!(merged
        .fact
        .get("data")
        .and_then(|d| d.get(today.to_string()))
        .and_then(|day| day.get("GPV3.2"))
        .is_some());

    let reqs = vec![DtekAddressLookupRequest {
        subscription_key: "S1".into(),
        city: String::new(),
        street: "вул. Хрещатик".into(),
        house: "1".into(),
    }];
    let mut rows = HashMap::new();
    rows.insert("S1".into(), personal);
    let snap = to_legacy_region_snapshot(
        "kyiv",
        &empty_region,
        &reqs,
        &rows,
        &RegionSnapshotHints::default(),
        now,
    );
    assert!(snap.success);
    assert_eq!(snap.source_api_snapshot.map(|s| s.snapshot_id), Some(77));
    assert!(snap.address_results.get("S1").is_some_and(|r| r.success));
}

#[tokio::test]
async fn new_publication_activation_and_readiness_loop_tick_promote_bootstrap() -> TestResult {
    let harness = MockBotHarness::new();
    let cfg = test_config();
    let now = test_now();
    let db = PathBuf::from("state.db");

    let cp = registered_checkpoint(TEST_BOT_ID, now - ChronoDuration::minutes(30));
    harness.data_api_store.save_bootstrap(&db, &cp).await?;

    let new_sub = make_kyiv_personal_sub("S_NEW", 55, now - ChronoDuration::minutes(5));
    let new_binding = BotDataApiBinding {
        bot_id: TEST_BOT_ID,
        legacy_subscription_id: "S_NEW".into(),
        telegram_user_id: 55,
        user_subscription_id: 550,
        address_id: Some("addr-550".into()),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "вул. Хрещатик".into(),
        building: "1".into(),
        last_synchronized_at_utc: now,
        mapping_generation: "gen-new".into(),
    };
    let region = make_region_schedule("dtek-kyiv", "GPV3.2", Some(10), false);
    let mut old_personal = make_kyiv_personal_sub("S_OLD", 55, now - ChronoDuration::hours(2));
    populate_matching_today_day_message(&mut old_personal, &region, "GPV3.2");
    let old_binding = BotDataApiBinding {
        legacy_subscription_id: "S_OLD".into(),
        user_subscription_id: 551,
        mapping_generation: "gen-old".into(),
        ..new_binding.clone()
    };
    let mut regional_sub = ChannelSubscriptionState {
        subscription_id: "S_REG".into(),
        owner_user_id: 56,
        region_id: "kyiv".into(),
        manual_group_key: Some("GPV3.2".into()),
        group_key: Some("GPV3.2".into()),
        created_at_utc: now - ChronoDuration::hours(2),
        enabled: true,
        ..ChannelSubscriptionState::default()
    };
    populate_matching_today_day_message(&mut regional_sub, &region, "GPV3.2");

    harness
        .data_api_store
        .save_bindings(&db, &[new_binding, old_binding])
        .await?;
    harness
        .data_api
        .regions
        .lock()
        .insert("dtek-kyiv".into(), region);
    harness.data_api.users.lock().insert(
        55,
        DtekDataApiUser {
            id: 55,
            telegram_id: 55,
            address_limit: 5,
            address_count: 2,
            enabled: true,
            ..DtekDataApiUser::default()
        },
    );
    harness.data_api.subscriptions.lock().insert(
        55,
        vec![
            make_kyiv_api_row(550, "GPV3.2", true, false),
            make_kyiv_api_row(551, "GPV3.2", true, false),
        ],
    );

    let (mut runtime, handle) = BotRuntimeState::new();
    runtime
        .persistent
        .subscriptions
        .insert("S_NEW".into(), new_sub.clone());
    runtime
        .persistent
        .subscriptions
        .insert("S_OLD".into(), old_personal);
    runtime
        .persistent
        .subscriptions
        .insert("S_REG".into(), regional_sub);
    runtime.publish_snapshot();

    let mut routing = restore_local_connection_state(
        &db,
        &cfg,
        TEST_BOT_ID,
        harness.data_api_store.as_ref(),
        Some(&handle),
    )
    .await?;

    let activated_new = try_activate_new_publications(
        &db,
        &cfg,
        &mut routing,
        std::slice::from_ref(&new_sub),
        harness.data_api_store.as_ref(),
        Some(&handle),
        now,
    )
    .await?;
    assert_eq!(activated_new, 1);
    assert!(is_data_api_publication_active(
        &cfg, &routing, &new_sub, now
    ));

    let mut loop_state = ReadinessLoopState::default();
    let ports = harness.ports();
    let tick = run_readiness_loop_tick(
        &db,
        &cfg,
        &mut routing,
        &mut loop_state,
        &ports,
        &handle,
        now,
    )
    .await?;
    assert_eq!(tick.personal_activated, 1);
    assert_eq!(tick.regional_activated, 1);
    assert!(tick.bootstrap_activated);
    assert_eq!(
        routing.checkpoint.as_ref().map(|c| c.phase),
        Some(BotDataApiBootstrapPhase::Active)
    );

    runtime.drain_commands();
    assert_eq!(
        runtime.data_api_checkpoint.as_ref().map(|c| c.phase),
        Some(BotDataApiBootstrapPhase::Active)
    );
    assert_eq!(runtime.data_api_binding_cutovers.len(), 2);
    assert!(runtime.data_api_regional_activations.contains_key("S_REG"));

    runtime.persistent.source_sync_regions.insert(
        "kyiv".into(),
        SourceSyncRegionState {
            is_unavailable: true,
            ..SourceSyncRegionState::default()
        },
    );
    assert!(!is_fence_region_healthy(&runtime.persistent, "kyiv"));
    Ok(())
}

// ── 4. Canonical Telegram Status Worker Tests ────────────────────────────────

#[tokio::test]
async fn status_worker_enforces_canonical_guard_429_backoff_and_batch_limit() -> TestResult {
    assert_eq!(compute_status_retry_delay_secs(0, None), 30);
    assert_eq!(compute_status_retry_delay_secs(1, None), 60);
    assert_eq!(compute_status_retry_delay_secs(7, None), 3600);
    assert_eq!(compute_status_retry_delay_secs(0, Some(120)), 120);
    assert_eq!(compute_status_retry_delay_secs(2, Some(10)), 120);

    let harness = MockBotHarness::new();
    let api = ProgrammableDataApi::new();
    let worker = BotDataApiStatusWorker::new();
    let db = PathBuf::from("state.db");
    let t0 = test_now();

    harness
        .data_api_store
        .enqueue_status_transition(
            &db,
            &BotDataApiTelegramTransition {
                bot_id: TEST_BOT_ID,
                telegram_user_id: 701,
                blocked: true,
                occurred_at_utc: t0,
            },
        )
        .await?;

    // Non-canonical (staging) bot MUST NOT drain queue
    let staging_count = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID + 999),
                enabled: true,
                now_utc: t0,
            },
        )
        .await?;
    assert_eq!(staging_count, 0);
    assert!(api.inner.reported_statuses.lock().is_empty());

    // 429 rate-limit triggers retry + bot-wide cooldown honoring retry_after_secs (90s > 30s)
    *api.fail_status_with.lock() = Some(BotLogicError::DataApi {
        classification: "rate_limited".into(),
        status_code: Some(429),
        retry_after_secs: Some(90),
        message: "slow down".into(),
    });
    let rate_limited = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID),
                enabled: true,
                now_utc: t0,
            },
        )
        .await?;
    assert_eq!(rate_limited, 0);
    assert_eq!(worker.next_allowed_utc(), t0 + ChronoDuration::seconds(90));

    // Tick during cooldown window skips without calling API
    let during_cooldown = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID),
                enabled: true,
                now_utc: t0 + ChronoDuration::seconds(30),
            },
        )
        .await?;
    assert_eq!(during_cooldown, 0);

    // Tick after cooldown delivers cleanly
    let delivered = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID),
                enabled: true,
                now_utc: t0 + ChronoDuration::seconds(91),
            },
        )
        .await?;
    assert_eq!(delivered, 1);
    assert_eq!(*api.inner.reported_statuses.lock(), vec![(701, true)]);

    // Enqueue 25 items -> single tick caps at 20 transitions
    for i in 1..=25i64 {
        harness
            .data_api_store
            .enqueue_status_transition(
                &db,
                &BotDataApiTelegramTransition {
                    bot_id: TEST_BOT_ID,
                    telegram_user_id: 800 + i,
                    blocked: false,
                    occurred_at_utc: t0 + ChronoDuration::seconds(100),
                },
            )
            .await?;
    }
    let capped = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID),
                enabled: true,
                now_utc: t0 + ChronoDuration::seconds(100),
            },
        )
        .await?;
    assert_eq!(capped, 20);
    assert_eq!(harness.data_api_store.status_transitions.lock().len(), 5);
    Ok(())
}

// ── 5. Change Feed Consumer Tests ────────────────────────────────────────────

#[tokio::test]
async fn change_feed_cursor_reset_dispatch_retry_and_cancel_lease_release() -> TestResult {
    assert_eq!(compute_dispatch_retry_delay(1), Duration::from_secs(1));
    assert_eq!(compute_dispatch_retry_delay(2), Duration::from_secs(2));
    assert_eq!(compute_dispatch_retry_delay(5), Duration::from_secs(16));
    assert_eq!(compute_dispatch_retry_delay(6), Duration::from_secs(30));
    assert_eq!(
        compute_receive_backoff(1, Some(401), None),
        Duration::from_secs(60)
    );
    assert_eq!(
        compute_receive_backoff(2, Some(503), None),
        Duration::from_secs(4)
    );
    assert_eq!(
        compute_receive_backoff(1, Some(429), Some(45)),
        Duration::from_secs(45)
    );

    let harness = MockBotHarness::new();
    let api = ProgrammableDataApi::new();
    let db = PathBuf::from("state.db");
    let runner = ChangeFeedRunner::new(db.clone(), TEST_BOT_ID, TEST_BASE_URL, "tok");
    assert_eq!(
        runner.scope,
        change_feed_scope(TEST_BOT_ID, &format!("{TEST_BASE_URL}\ntok"))
    );

    let cursor_1 = DataApiChangeCursor {
        epoch: "ep-1".into(),
        regional: 10,
        address: 20,
    };
    api.inner.change_pages.lock().push_back(DataApiChangePage {
        cursor: cursor_1.clone(),
        reset: false,
        regions: vec![DataApiChangeHint {
            target: "dtek-kyiv".into(),
            version: 10,
            observed_at: Some(test_now()),
        }],
        addresses: vec![DataApiChangeHint {
            target: "addr-1".into(),
            version: 20,
            observed_at: Some(test_now()),
        }],
    });
    let mut failures = 0u32;
    let poll1 = runner
        .poll_once(&api, harness.data_api_store.as_ref(), None, &mut failures)
        .await?;
    assert!(matches!(
        poll1,
        ChangeFeedPollOutcome::Queued {
            regions_queued: 1,
            addresses_queued: 1,
            initialized: true,
            ..
        }
    ));

    // Poll API reset with cursor rewind -> RewindRequired
    api.inner.change_pages.lock().push_back(DataApiChangePage {
        cursor: DataApiChangeCursor {
            epoch: "ep-2".into(),
            regional: 1,
            address: 1,
        },
        reset: true,
        regions: Vec::new(),
        addresses: Vec::new(),
    });
    let poll_rewind = runner
        .poll_once(
            &api,
            harness.data_api_store.as_ref(),
            Some(&cursor_1),
            &mut failures,
        )
        .await?;
    assert!(matches!(
        poll_rewind,
        ChangeFeedPollOutcome::RewindRequired { .. }
    ));

    // Poll error -> Backoff
    *api.fail_changes_with.lock() = Some(BotLogicError::DataApi {
        classification: "unauthorized".into(),
        status_code: Some(401),
        retry_after_secs: None,
        message: "auth failed".into(),
    });
    let poll_err = runner
        .poll_once(
            &api,
            harness.data_api_store.as_ref(),
            Some(&cursor_1),
            &mut failures,
        )
        .await?;
    assert!(matches!(
        poll_err,
        ChangeFeedPollOutcome::Backoff {
            status_code: Some(401),
            delay,
            ..
        } if delay == Duration::from_secs(60)
    ));

    // Dispatch region: first attempt returns Ok(false) -> Deferred(1s); second succeeds
    let region_calls = Arc::new(AtomicUsize::new(0));
    let addr_calls = Arc::new(AtomicUsize::new(0));
    let region_calls_cb = Arc::clone(&region_calls);
    let addr_calls_cb = Arc::clone(&addr_calls);
    let handlers = ChangeFeedHandlers::new(
        move |_target, _ver| {
            let c = Arc::clone(&region_calls_cb);
            async move {
                let n = c.fetch_add(1, Ordering::SeqCst);
                Ok(n >= 1)
            }
        },
        move |_target, _ver| {
            let c = Arc::clone(&addr_calls_cb);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
        },
        move |_target, _ver| async move { Ok(true) },
        move || async move { Ok(()) },
    );

    let cancel = CancellationToken::new();
    let d1 = runner
        .dispatch_one(
            "region",
            harness.data_api_store.as_ref(),
            &handlers,
            &cancel,
            test_now(),
        )
        .await?;
    assert_eq!(
        d1,
        ChangeFeedDispatchOutcome::Deferred {
            kind: "region".into(),
            target: "dtek-kyiv".into(),
            version: 10,
            retry_in: Duration::from_secs(1),
        }
    );
    let d2 = runner
        .dispatch_one(
            "region",
            harness.data_api_store.as_ref(),
            &handlers,
            &cancel,
            test_now(),
        )
        .await?;
    assert_eq!(
        d2,
        ChangeFeedDispatchOutcome::Completed {
            kind: "region".into(),
            target: "dtek-kyiv".into(),
            version: 10,
            wake_address_graph: false,
        }
    );

    let d_addr = runner
        .dispatch_one(
            "address",
            harness.data_api_store.as_ref(),
            &handlers,
            &cancel,
            test_now(),
        )
        .await?;
    assert_eq!(
        d_addr,
        ChangeFeedDispatchOutcome::Completed {
            kind: "address".into(),
            target: "addr-1".into(),
            version: 20,
            wake_address_graph: true,
        }
    );

    // Cancellation during in-flight dispatch releases lease cleanly back to queue
    harness
        .data_api_store
        .change_jobs
        .lock()
        .push_back(DataApiChangeJob {
            kind: "address-graph".into(),
            target: "addr-slow".into(),
            version: 99,
            attempt: 1,
            lease_token: "l-99".into(),
        });
    let cancel_slow = CancellationToken::new();
    let cancel_trigger = cancel_slow.clone();
    let slow_handlers = ChangeFeedHandlers::new(
        |_, _| async { Ok(true) },
        |_, _| async { Ok(true) },
        move |_, _| {
            let tok = cancel_trigger.clone();
            async move {
                tok.cancel();
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(true)
            }
        },
        || async { Ok(()) },
    );
    let cancelled = runner
        .dispatch_one(
            "address-graph",
            harness.data_api_store.as_ref(),
            &slow_handlers,
            &cancel_slow,
            test_now(),
        )
        .await?;
    assert_eq!(
        cancelled,
        ChangeFeedDispatchOutcome::CancelledLeaseReleased {
            kind: "address-graph".into(),
            target: "addr-slow".into(),
            version: 99,
        }
    );
    assert_eq!(harness.data_api_store.change_jobs.lock().len(), 1);
    Ok(())
}

#[tokio::test]
async fn change_feed_session_handles_rewind_and_calls_reset() -> TestResult {
    let harness = MockBotHarness::new();
    let db = PathBuf::from("state.db");
    let runner = ChangeFeedRunner::new(db, TEST_BOT_ID, TEST_BASE_URL, "tok");
    let (_, handle) = BotRuntimeState::new();

    *harness.data_api_store.change_cursor.lock() = Some(DataApiChangeCursor {
        epoch: "ep-1".into(),
        regional: 50,
        address: 60,
    });
    harness
        .data_api
        .change_pages
        .lock()
        .push_back(DataApiChangePage {
            cursor: DataApiChangeCursor {
                epoch: "ep-2".into(),
                regional: 3,
                address: 4,
            },
            reset: true,
            regions: Vec::new(),
            addresses: Vec::new(),
        });

    let reset_called = Arc::new(AtomicBool::new(false));
    let reset_flag = Arc::clone(&reset_called);
    let handlers = Arc::new(ChangeFeedHandlers::new(
        |_, _| async { Ok(true) },
        |_, _| async { Ok(true) },
        |_, _| async { Ok(true) },
        move || {
            let f = Arc::clone(&reset_flag);
            async move {
                f.store(true, Ordering::SeqCst);
                Ok(())
            }
        },
    ));

    runner
        .run_change_feed_session(
            harness.data_api.clone(),
            harness.data_api_store.clone(),
            handlers,
            &handle,
            CancellationToken::new(),
        )
        .await?;

    assert!(reset_called.load(Ordering::SeqCst));
    assert_eq!(
        harness
            .data_api_store
            .change_cursor
            .lock()
            .as_ref()
            .map(|c| c.epoch.as_str()),
        Some("ep-2")
    );
    Ok(())
}

// ── 6. Reference Schedules & Notice Cooldown Tests ───────────────────────────

#[tokio::test]
async fn reference_schedule_fallback_notice_requires_24h_unconfirmed_and_deduplicates() -> TestResult {
    let harness = MockBotHarness::new();
    let cfg = test_config();
    let db = PathBuf::from("state.db");
    let t0 = test_now();

    let local_chat = make_kyiv_personal_sub("S_REF_CHAT", 808, t0 - ChronoDuration::days(2));
    let mut local_channel = make_kyiv_personal_sub("S_REF_CHAN", 808, t0 - ChronoDuration::days(2));
    local_channel.channel_chat_id = "-100123456".into();

    let mut region = make_region_schedule("dtek-kyiv", "GPV3.2", Some(10), false);
    // Test advances clock across multiple Kyiv calendar days.
    let today_date = t0.with_timezone(&KYIV_TZ).date_naive();
    if let Some(data_map) = region
        .fact
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
    {
        for offset_days in [1_u64, 2_u64, 3_u64, 4_u64] {
            let day = today_date + chrono::Days::new(offset_days);
            let epoch = local_day_epoch(day, KYIV_TZ);
            data_map.insert(
                epoch.to_string(),
                json!({ "GPV3.2": make_24h_hours(Some(10)) }),
            );
        }
    }

    let mut waiting = make_kyiv_api_row(80, "GPV3.2", false, false);
    waiting.schedule_fallback = Some(DtekDataApiScheduleFallback {
        status: "available".into(),
        groups: vec!["GPV3.2".into()],
        group_confirmed: false,
        display_schedule: true,
        lines: vec![DtekDataApiReferenceLine {
            id: "ref-1".into(),
            label: "Лінія 1".into(),
            group: "GPV3.2".into(),
            group_name: Some("Група 3.2".into()),
            schedule: json!({ "context_only": true }),
        }],
        ..DtekDataApiScheduleFallback::default()
    });
    let confirmed = make_kyiv_api_row(80, "GPV3.2", true, false);

    let fallback = usable_reference_schedule(&local_chat, Some(&waiting), t0)
        .ok_or("expected usable reference schedule")?;
    assert!(fallback.success);
    assert_eq!(
        fallback.disposition,
        DtekAddressLookupDisposition::ReferenceOnly
    );
    assert_eq!(fallback.group_key.as_deref(), Some("GPV3.2"));

    assert!(!selected_line_missing(&confirmed, Some("1")));
    assert!(selected_line_missing(&confirmed, Some("2")));

    harness
        .data_api
        .regions
        .lock()
        .insert("dtek-kyiv".into(), region.clone());
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(808, vec![waiting.clone()]);

    let ports = harness.ports();

    // 1. First observation on both chat & channel publications (same owner + address):
    //    records unconfirmed state, sends ZERO Telegram messages immediately.
    let o1 = observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &waiting,
        Some(&local_chat),
        Some(&region),
        &ports,
        None,
        t0,
    )
    .await?;
    assert_eq!(o1, ReferenceNoticeObservationOutcome::RecordedUnconfirmed);
    let o2 = observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &waiting,
        Some(&local_channel),
        Some(&region),
        &ports,
        None,
        t0 + ChronoDuration::minutes(1),
    )
    .await?;
    assert_eq!(o2, ReferenceNoticeObservationOutcome::RecordedUnconfirmed);
    assert_eq!(harness.data_api_store.reference_notices.lock().len(), 1);
    assert!(harness.telegram.recorded_calls().is_empty());

    // 2. Delivery attempts before 24h continuous unconfirmed duration send NOTHING.
    let d_early = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t0 + ChronoDuration::hours(12),
    )
    .await?;
    assert_eq!(d_early.claimed, 0);
    assert_eq!(d_early.delivered, 0);
    assert!(harness.telegram.recorded_calls().is_empty());

    // 3. Brief DTEK hiccup recovers before 24h -> clears pending notice, nothing sent even at +25h!
    let o_recover = observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &confirmed,
        Some(&local_chat),
        Some(&region),
        &ports,
        None,
        t0 + ChronoDuration::hours(12),
    )
    .await?;
    assert_eq!(o_recover, ReferenceNoticeObservationOutcome::Cleared);
    let d_after_recover = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t0 + ChronoDuration::hours(25),
    )
    .await?;
    assert_eq!(d_after_recover.claimed, 0);
    assert!(harness.telegram.recorded_calls().is_empty());

    // 4. Address stays continuously unconfirmed for a full 24h -> delivers EXACTLY ONE notice
    //    for the (owner, address) pair (not two for chat + channel).
    let t_fail = t0 + ChronoDuration::hours(26);
    observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &waiting,
        Some(&local_chat),
        Some(&region),
        &ports,
        None,
        t_fail,
    )
    .await?;
    observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &waiting,
        Some(&local_channel),
        Some(&region),
        &ports,
        None,
        t_fail + ChronoDuration::hours(12),
    )
    .await?;
    let d_23h = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t_fail + ChronoDuration::hours(23),
    )
    .await?;
    assert_eq!(d_23h.delivered, 0);

    let d_24h = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t_fail + ChronoDuration::hours(24),
    )
    .await?;
    assert_eq!(d_24h.claimed, 1);
    assert_eq!(d_24h.delivered, 1);
    assert_eq!(harness.telegram.recorded_calls().len(), 1);

    // 5. While remaining continuously unconfirmed, does NOT spam again.
    let d_repeat = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t_fail + ChronoDuration::hours(25),
    )
    .await?;
    assert_eq!(d_repeat.claimed, 0);
    assert_eq!(harness.telegram.recorded_calls().len(), 1);

    // 6. Fresh recovery right before delivery clears pending notice without sending.
    let t_recover_cycle = t_fail + ChronoDuration::hours(26);
    observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &confirmed,
        Some(&local_chat),
        Some(&region),
        &ports,
        None,
        t_recover_cycle,
    )
    .await?;
    observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &waiting,
        Some(&local_chat),
        Some(&region),
        &ports,
        None,
        t_recover_cycle + ChronoDuration::hours(1),
    )
    .await?;
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(808, vec![confirmed.clone()]);
    let d_fresh_ok = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t_recover_cycle + ChronoDuration::hours(26),
    )
    .await?;
    assert_eq!(d_fresh_ok.claimed, 1);
    assert_eq!(d_fresh_ok.cleared, 1);
    assert_eq!(d_fresh_ok.delivered, 0);
    assert_eq!(harness.telegram.recorded_calls().len(), 1);

    // 7. Blocked private recipient is skipped cleanly without calling Telegram send_text.
    let t_blocked = t_recover_cycle + ChronoDuration::hours(27);
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(808, vec![waiting.clone()]);
    observe_reference_address(
        &db,
        &cfg,
        TEST_BOT_ID,
        808,
        &waiting,
        Some(&local_chat),
        Some(&region),
        &ports,
        None,
        t_blocked,
    )
    .await?;
    harness
        .telegram
        .blocked_users
        .lock()
        .insert(808, t_blocked + ChronoDuration::hours(24));
    let d_blocked = deliver_reference_schedule_notices(
        &db,
        &cfg,
        TEST_BOT_ID,
        &ports,
        None,
        t_blocked + ChronoDuration::hours(24),
    )
    .await?;
    assert_eq!(d_blocked.claimed, 1);
    assert_eq!(d_blocked.blocked, 1);
    assert_eq!(d_blocked.delivered, 0);
    assert_eq!(harness.telegram.recorded_calls().len(), 1);
    Ok(())
}

// ── 7. Shared Address Manage UI & API/MQTT Cabinet Tests ─────────────────────

fn shared_button<'a>(buttons: &'a [Vec<InlineButton>], callback: &str) -> Option<&'a str> {
    buttons.iter().flatten().find_map(|button| match button {
        InlineButton::Callback { text, data } if data == callback => Some(text.as_str()),
        _ => None,
    })
}

#[test]
fn shared_manage_list_returns_to_setup_and_schedules_and_keeps_address_page() {
    use super::build_shared_manage_list_view;

    let mut user = DtekDataApiUser {
        enabled: true,
        address_limit: 7,
        ..Default::default()
    };
    let (text, empty) = build_shared_manage_list_view(&user, &[], 0, None);
    assert!(text.contains("Нова адреса"));
    assert_eq!(
        shared_button(&empty, "manage:add:0"),
        Some("➕ Нова адреса")
    );
    assert!(shared_button(&empty, "manage:new:0").is_some());
    assert!(shared_button(&empty, "shared:legacy:0").is_none());
    user.address_count = 7;
    let addresses = (1..=7)
        .map(|id| {
            let mut row = make_kyiv_api_row(id, "GPV3.2", true, false);
            row.building = id.to_string();
            row
        })
        .collect::<Vec<_>>();
    let (text, buttons) = build_shared_manage_list_view(&user, &addresses, 90, None);
    assert!(text.contains("Збережені адреси") && text.contains("7 з 7"));
    assert!(text.contains("додати чат") && text.contains("Ліміт"));
    let last_address = shared_button(&buttons, "shared:open:7|1").unwrap_or_default();
    assert!(last_address.contains("Хрещатик") && last_address.ends_with('7'));
    assert!(shared_button(&buttons, "shared:list:0").is_some());
    assert!(shared_button(&buttons, "shared:refresh:1").is_some());
    assert_eq!(
        shared_button(&buttons, "manage:schedules:0"),
        Some(crate::parsing::MAIN_MENU_SCHEDULES_BUTTON)
    );
    assert!(shared_button(&buttons, "shared:legacy:0").is_none());
}

#[test]
fn shared_manage_card_separates_chat_from_global_controls_without_losing_pages() {
    use super::build_shared_manage_card_view;

    let mut row = make_kyiv_api_row(10, "GPV3.2", true, false);
    let (text, empty) = build_shared_manage_card_view(&row, &[], 3, 0, None);
    assert!(text.contains("Додати чат або канал"));
    assert_eq!(
        shared_button(&empty, "shared:bind:10|3"),
        Some("➕ Додати чат або канал")
    );

    let mut chats = (1..=7)
        .map(|id| make_kyiv_personal_sub(&format!("S{id}"), 4242, test_now()))
        .collect::<Vec<_>>();
    chats[6].channel_chat_id = "-100456".into();
    chats[6].channel_display_name = "Будинок".into();
    chats[6].message_thread_id = Some(33);
    chats[6].message_thread_name = Some("Новини".into());
    chats[6].enabled = false;
    let (text, buttons) = build_shared_manage_card_view(&row, &chats, 3, 8, None);
    assert!(text.contains("лише його") && text.contains("у всіх чатах"));
    assert!(text.contains("6 із 7") && text.contains("Сторінка 2 із 2"));
    let callback = format!(
        "manage:open:{}",
        crate::parsing::build_manage_target_payload("S7", 3)
    );
    let label = shared_button(&buttons, &callback).unwrap_or_default();
    assert!(label.contains("⏸") && label.contains("Будинок") && label.contains("Новини"));
    for data in [
        "shared:list:3",
        "shared:open:10|3|0",
        "shared:pause:10|3|1",
        "shared:delete:10|3|1",
        "shared:bind:10|3",
    ] {
        assert!(shared_button(&buttons, data).is_some(), "{data}");
    }
    row.enabled = false;
    let (text, buttons) = build_shared_manage_card_view(&row, &chats, 3, 1, None);
    assert!(text.contains("на паузі в усіх чатах"));
    assert!(shared_button(&buttons, "shared:resume:10|3|1").is_some());
    assert!(shared_button(&buttons, "shared:pause:10|3|1").is_none());
}

#[tokio::test]
async fn shared_manage_card_never_discloses_an_address_outside_the_owner_chat() -> TestResult {
    let harness = MockBotHarness::new();
    let (runtime, _handle) = BotRuntimeState::new();
    let state = Rc::new(RefCell::new(runtime));
    let ports = harness.ports();
    let cfg = test_config();
    let row = make_kyiv_api_row(10, "GPV3.2", true, false);
    for chat_id in [-100456, 1234] {
        let request = super::SharedCardRequest {
            user_id: 4242,
            chat_id,
            list_page: 0,
            binding_page: 0,
            edit_message_id: None,
            notice: None,
        };
        assert!(!super::render_shared_address_card(&state, &ports, &cfg, &row, &request).await?);
    }
    assert!(harness.telegram.recorded_calls().is_empty());
    Ok(())
}

#[tokio::test]
async fn saved_address_reuse_requires_current_owner_and_confirmation() -> TestResult {
    use crate::fsm::manage::{build_address_edit_quota_view, saved_address_reuse_callback};

    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = test_config();
    let now = Utc::now();
    let user_id = 4242;
    let user = DtekDataApiUser {
        id: user_id,
        telegram_id: user_id,
        enabled: true,
        address_limit: 1,
        address_count: 1,
        ..Default::default()
    };
    let mut local = make_kyiv_personal_sub("publication-with-long-id", user_id, test_now());
    local.house = "9".into();
    local.address_label = "Київ, вул. Хрещатик, 9".into();
    let row = make_kyiv_api_row(10, "GPV3.2", true, false);
    let (mut runtime, _handle) = BotRuntimeState::new();
    runtime.set_bot_user_id(TEST_BOT_ID);
    runtime.data_api_checkpoint = Some(registered_checkpoint(TEST_BOT_ID, test_now()));
    runtime
        .persistent
        .subscriptions
        .insert(local.subscription_id.clone(), local.clone());
    let state = Rc::new(RefCell::new(runtime));
    let ui = Rc::new(RefCell::new(SharedManageUiState::default()));
    harness.data_api.users.lock().insert(user_id, user.clone());
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(user_id, vec![row.clone()]);

    let has_button = |data: &str| {
        harness.telegram.recorded_calls().iter().any(|call| {
            matches!(call,
                RecordedTelegramCall::EditInlineKeyboard { rows, chat_id, .. }
                | RecordedTelegramCall::SendInlineKeyboard { rows, chat_id, .. }
                if *chat_id == user_id && shared_button(rows, data).is_some()
            )
        })
    };
    let list = saved_address_reuse_callback(&local, None, 3);
    let select = saved_address_reuse_callback(&local, Some(row.id), 3);
    let (_, buttons) = build_address_edit_quota_view(&local, &user, 3);
    assert!(shared_button(&buttons, &list).is_some());
    assert!(select.starts_with("shared:rs:~") && select.contains("|10|3|") && select.len() <= 64);
    let input = SharedCallbackInput {
        chat_id: user_id,
        user_id,
        message_id: 101,
        callback_id: "list",
        data: Some(&list),
        now_utc: now,
    };
    assert_eq!(
        handle_shared_callback(&state, &ui, &ports, &cfg, &input).await?,
        SharedCallbackOutcome::Handled
    );
    assert!(has_button(&select));
    assert!(state.borrow().persistent.setup_sessions.is_empty());

    // A genuine, previously issued button becomes stale when the target changes.
    let mut previous = local.clone();
    previous.house = "8".into();
    let stale = saved_address_reuse_callback(&previous, Some(row.id), 3);
    assert_ne!(stale, select);
    for (callback_id, chat_id, data) in [
        ("stale", user_id, &stale),
        ("foreign", -100456, &select),
        ("deleted", user_id, &select),
    ] {
        if callback_id == "deleted" {
            harness
                .data_api
                .subscriptions
                .lock()
                .insert(user_id, Vec::new());
        }
        let request = SharedCallbackInput {
            callback_id,
            chat_id,
            data: Some(data),
            ..input.clone()
        };
        assert_eq!(
            handle_shared_callback(&state, &ui, &ports, &cfg, &request).await?,
            SharedCallbackOutcome::Handled
        );
        let s = state.borrow();
        assert!(s.persistent.setup_sessions.is_empty(), "{callback_id}");
        assert_eq!(
            json!(s.persistent.subscriptions[&local.subscription_id]),
            json!(local)
        );
        assert!(s.data_api_saved_bindings.is_empty());
    }

    harness
        .data_api
        .subscriptions
        .lock()
        .insert(user_id, vec![row.clone()]);
    let request = SharedCallbackInput {
        callback_id: "pick",
        data: Some(&select),
        ..input
    };
    let result = handle_shared_callback(&state, &ui, &ports, &cfg, &request).await?;
    assert!(
        matches!(result, SharedCallbackOutcome::BindSessionStarted {
        subscription_id, needs_line_choice: true, ..
    } if subscription_id == row.id),
        "{result:?}"
    );
    // Even this one-line address needs a separate confirmation in edit mode.
    crate::fsm::continue_shared_bind_session(&state, &ports, &cfg, user_id, true).await?;
    let revision = state.borrow().persistent.setup_sessions[&user_id.to_string()].setup_view_revision;
    let confirm = format!("setup:group_confirm:ok|r{revision}");
    assert!(has_button(&confirm));
    let message_id = {
        let s = state.borrow();
        let session = &s.persistent.setup_sessions[&user_id.to_string()];
        assert_eq!(session.editing_subscription_id, local.subscription_id);
        assert_eq!(session.binding_shared_address_id, row.id);
        assert_eq!(session.manage_return_list_page, 3);
        assert_eq!(
            json!(s.persistent.subscriptions[&local.subscription_id]),
            json!(local)
        );
        assert!(s.data_api_saved_bindings.is_empty());
        session
            .setup_wizard_message_id
            .ok_or("missing confirmation message")?
    };
    crate::fsm::handle_setup_callback(
        &state, &ports, &cfg, user_id, user_id, message_id, "confirm", &confirm,
    )
    .await?;
    let s = state.borrow();
    assert!(s.persistent.setup_sessions.is_empty());
    assert_eq!(s.persistent.subscriptions.len(), 1);
    let edited = &s.persistent.subscriptions[&local.subscription_id];
    assert_eq!(edited.channel_chat_id, local.channel_chat_id);
    assert_eq!(edited.house, row.building);
    assert_eq!(
        s.data_api_saved_bindings[&local.subscription_id].user_subscription_id,
        row.id
    );
    assert_eq!(harness.data_api.subscriptions.lock()[&user_id].len(), 1);
    Ok(())
}

#[tokio::test]
async fn shared_manage_cabinet_list_pause_resume_delete_bind_and_legacy() -> TestResult {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = test_config();
    let now = test_now();
    let user_id = 4242i64;

    assert_eq!(
        resolve_api_cabinet_web_app_url(&cfg),
        "https://power-api.example.invalid/telegram"
    );

    let (mut runtime, _handle) = BotRuntimeState::new();
    runtime.set_bot_user_id(TEST_BOT_ID);
    runtime.data_api_checkpoint = Some(registered_checkpoint(
        TEST_BOT_ID,
        now - ChronoDuration::hours(1),
    ));

    let local_sub = make_kyiv_personal_sub("S_LINKED", user_id, now - ChronoDuration::hours(2));
    let mut sibling_sub =
        make_kyiv_personal_sub("S_SIBLING", user_id, now - ChronoDuration::hours(2));
    sibling_sub.selected_line_id = "2".into();
    sibling_sub.group_key = Some("GPV4.1".into());
    assert_eq!(
        publication_button_hint(&local_sub, &[local_sub.clone(), sibling_sub]),
        "гр. 3.2"
    );

    runtime
        .persistent
        .subscriptions
        .insert("S_LINKED".into(), local_sub);
    runtime.persistent.setup_sessions.insert(
        user_id.to_string(),
        SetupSessionState {
            user_id,
            chat_id: user_id,
            setup_wizard_message_id: Some(777),
            ..SetupSessionState::default()
        },
    );
    runtime.data_api_saved_bindings.insert(
        "S_LINKED".into(),
        BotDataApiBinding {
            bot_id: TEST_BOT_ID,
            legacy_subscription_id: "S_LINKED".into(),
            telegram_user_id: user_id,
            user_subscription_id: 10,
            address_id: Some("addr-10".into()),
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: "вул. Хрещатик".into(),
            building: "1".into(),
            last_synchronized_at_utc: now,
            mapping_generation: "g1".into(),
        },
    );

    harness.data_api.users.lock().insert(
        user_id,
        DtekDataApiUser {
            id: user_id,
            telegram_id: user_id,
            address_limit: 3,
            address_count: 1,
            enabled: true,
            ..DtekDataApiUser::default()
        },
    );
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(user_id, vec![make_kyiv_api_row(10, "GPV3.2", true, false)]);

    let state = Rc::new(RefCell::new(runtime));
    let ui_state = Rc::new(RefCell::new(SharedManageUiState::default()));

    // 1. /api cabinet shows user status, quota, and WebApp link
    let sent_cab = send_api_cabinet(&state, &ports, &cfg, user_id, user_id).await?;
    assert!(sent_cab);
    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendInlineKeyboard { text, rows, .. }
            if text.contains("Використано адрес: 1/3")
            && rows.first().is_some_and(|r| r.iter().any(|b| matches!(b, InlineButton::WebApp { url, .. } if url == "https://power-api.example.invalid/telegram")))
    )));

    // 2. render_shared_addresses_list
    assert!(
        render_shared_addresses_list(
            &state,
            &ui_state,
            &ports,
            &cfg,
            &SharedListRequest {
                chat_id: user_id,
                user_id,
                requested_page: 0,
                edit_message_id: None,
                notice: None,
                now_utc: now,
            },
        )
        .await?
    );

    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(
            call,
            RecordedTelegramCall::SendInlineKeyboard { text, rows, .. }
                if text.contains("Збережені адреси")
                    && shared_button(rows, "manage:schedules:0")
                        == Some(crate::parsing::MAIN_MENU_SCHEDULE_BUTTON)
                    && shared_button(rows, "manage:new:0").is_some()
        )));

    // 3. shared:open:10|0 renders address card with linked local chat
    let open_res = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-open",
            data: Some("shared:open:10|0"),
            now_utc: now,
        },
    )
    .await?;
    assert_eq!(open_res, SharedCallbackOutcome::Handled);

    // 4. shared:pause:10|0 issues confirmation token; stale token rejected; valid token pauses
    let _ = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-pause",
            data: Some("shared:pause:10|0"),
            now_utc: now,
        },
    )
    .await?;
    let pause_token = ui_state
        .borrow()
        .confirmations
        .get(&user_id)
        .ok_or("missing pause confirmation")?
        .token
        .clone();

    // Invalid token does NOT pause subscription
    let _ = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-bad-tok",
            data: Some("shared:pause_ok:WRONG_TOKEN"),
            now_utc: now,
        },
    )
    .await?;
    assert!(harness
        .data_api
        .subscriptions
        .lock()
        .get(&user_id)
        .and_then(|v| v.first())
        .is_some_and(|s| s.enabled));

    let pause_ok = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-pause-ok",
            data: Some(&format!("shared:pause_ok:{pause_token}")),
            now_utc: now,
        },
    )
    .await?;
    assert_eq!(pause_ok, SharedCallbackOutcome::Handled);
    assert!(harness
        .data_api
        .subscriptions
        .lock()
        .get(&user_id)
        .and_then(|v| v.first())
        .is_some_and(|s| !s.enabled));

    // 5. shared:resume:10|0 directly resumes (no WidgetsBeta confirmation)
    let resume_res = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-resume",
            data: Some("shared:resume:10|0"),
            now_utc: now,
        },
    )
    .await?;
    assert_eq!(resume_res, SharedCallbackOutcome::Handled);
    assert!(harness
        .data_api
        .subscriptions
        .lock()
        .get(&user_id)
        .and_then(|v| v.first())
        .is_some_and(|s| s.enabled));

    // 6. shared:bind:10|0 starts SetupSessionState and retires old wizard message 777
    let bind_res = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-bind",
            data: Some("shared:bind:10|0"),
            now_utc: now,
        },
    )
    .await?;
    assert_eq!(
        bind_res,
        SharedCallbackOutcome::BindSessionStarted {
            subscription_id: 10,
            needs_line_choice: false,
            retire_message_ids: vec![777],
        }
    );
    assert_eq!(
        state
            .borrow()
            .persistent
            .setup_sessions
            .get(&user_id.to_string())
            .map(|s| s.binding_shared_address_id),
        Some(10)
    );

    // 7. shared:legacy:0 switches to local /channels view & subsequent manage:list routes back
    let legacy_res = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-legacy",
            data: Some("shared:legacy:0"),
            now_utc: now,
        },
    )
    .await?;
    assert!(matches!(
        legacy_res,
        SharedCallbackOutcome::SwitchToLocalChannels { page: 0, .. }
    ));
    let manage_list_return = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-mlist",
            data: Some("manage:list:2"),
            now_utc: now,
        },
    )
    .await?;
    assert!(matches!(
        manage_list_return,
        SharedCallbackOutcome::SwitchToLocalChannels { page: 2, .. }
    ));

    // 8. shared:delete -> shared:delete_ok deletes remotely & disables linked local publication
    let _ = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-del",
            data: Some("shared:delete:10|0"),
            now_utc: now,
        },
    )
    .await?;
    let del_token = ui_state
        .borrow()
        .confirmations
        .get(&user_id)
        .ok_or("missing delete confirmation")?
        .token
        .clone();
    let del_ok = handle_shared_callback(
        &state,
        &ui_state,
        &ports,
        &cfg,
        &SharedCallbackInput {
            chat_id: user_id,
            user_id,
            message_id: 101,
            callback_id: "cb-del-ok",
            data: Some(&format!("shared:delete_ok:{del_token}")),
            now_utc: now,
        },
    )
    .await?;
    assert_eq!(del_ok, SharedCallbackOutcome::Handled);
    assert!(harness
        .data_api
        .subscriptions
        .lock()
        .get(&user_id)
        .is_none_or(Vec::is_empty));
    assert!(state
        .borrow()
        .persistent
        .subscriptions
        .get("S_LINKED")
        .is_some_and(|s| !s.enabled));
    Ok(())
}

#[test]
fn debug_formatting_redacts_tokens_and_connection_keys() {
    let runner = ChangeFeedRunner::new(
        PathBuf::from("state.db"),
        TEST_BOT_ID,
        TEST_BASE_URL,
        "dtek_service_SUPER_SECRET_TOKEN_VALUE_1234567890",
    );
    let runner_dbg = format!("{runner:?}");
    assert!(!runner_dbg.contains("SUPER_SECRET_TOKEN_VALUE"));
    assert_eq!(runner.scope.len(), 64);

    let mut ui = SharedManageUiState::default();
    let req = IssueConfirmationRequest {
        user_id: 1,
        subscription_id: 10,
        list_page: 0,
        binding_page: 0,
        action: "delete",
        bot_token: "999:BOT_SECRET_TOKEN",
        connection_key: "https://api\ndtek_service_SECRET_CONN",
        now_utc: test_now(),
    };
    let req_dbg = format!("{req:?}");
    assert!(!req_dbg.contains("BOT_SECRET_TOKEN"));
    assert!(!req_dbg.contains("SECRET_CONN"));
    assert!(req_dbg.contains("[REDACTED]"));

    let conf = ui.issue_confirmation(&req);
    let conf_dbg = format!("{conf:?}");
    assert!(!conf_dbg.contains("BOT_SECRET_TOKEN"));
    assert!(!conf_dbg.contains("SECRET_CONN"));
    assert!(!conf_dbg.contains(&conf.token));
    assert!(conf_dbg.contains("[REDACTED]"));

    let ui_dbg = format!("{ui:?}");
    assert!(!ui_dbg.contains("BOT_SECRET_TOKEN"));
    assert!(!ui_dbg.contains("SECRET_CONN"));
}

#[tokio::test]
async fn shared_manage_ui_state_preserves_other_users_under_interleaving() -> TestResult {
    let harness = MockBotHarness::new();
    let cfg = test_config();
    let now = test_now();
    let user_a = 100_001;
    let user_b = 100_002;
    let mut runtime = BotRuntimeState::new().0;
    runtime.data_api_checkpoint = Some(BotDataApiBootstrapCheckpoint {
        api_base_url: TEST_BASE_URL.to_string(),
        bot_id: TEST_BOT_ID,
        bootstrap_id: "boot-interleave".to_string(),
        phase: BotDataApiBootstrapPhase::Active,
        ..BotDataApiBootstrapCheckpoint::default()
    });
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(user_a, vec![make_kyiv_api_row(10, "GPV1.1", true, false)]);
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(user_b, vec![make_kyiv_api_row(20, "GPV2.1", true, false)]);

    let ports = harness.ports();
    let state = Rc::new(RefCell::new(runtime));
    let ui_state = Rc::new(RefCell::new(SharedManageUiState::default()));

    // Issue confirmations for both users concurrently on a LocalSet; neither may wipe the other.
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let input_a = SharedCallbackInput {
                chat_id: user_a,
                user_id: user_a,
                message_id: 10,
                callback_id: "cb-a",
                data: Some("shared:pause:10|0"),
                now_utc: now,
            };
            let input_b = SharedCallbackInput {
                chat_id: user_b,
                user_id: user_b,
                message_id: 20,
                callback_id: "cb-b",
                data: Some("shared:delete:20|0"),
                now_utc: now,
            };
            let fut_a = handle_shared_callback(&state, &ui_state, &ports, &cfg, &input_a);
            let fut_b = handle_shared_callback(&state, &ui_state, &ports, &cfg, &input_b);
            let (res_a, res_b) = tokio::join!(fut_a, fut_b);
            assert_eq!(res_a?, SharedCallbackOutcome::Handled);
            assert_eq!(res_b?, SharedCallbackOutcome::Handled);
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await?;

    let ui = ui_state.borrow();
    assert_eq!(
        ui.confirmations.get(&user_a).map(|c| c.action.as_str()),
        Some("pause")
    );
    assert_eq!(
        ui.confirmations.get(&user_b).map(|c| c.action.as_str()),
        Some("delete")
    );
    Ok(())
}

#[tokio::test]
async fn status_worker_429_cooldown_does_not_use_high_row_attempt_backoff() -> TestResult {
    let harness = MockBotHarness::new();
    let db = PathBuf::from("/mock/status_429_cap.db");
    let t0 = test_now();

    // Enqueue a row and simulate 7 prior failed attempts so row exponential backoff = 3600s.
    harness
        .data_api_store
        .enqueue_status_transition(
            &db,
            &BotDataApiTelegramTransition {
                bot_id: TEST_BOT_ID,
                telegram_user_id: 4242,
                blocked: true,
                occurred_at_utc: t0,
            },
        )
        .await?;
    {
        let mut rows = harness.data_api_store.status_transitions.lock();
        for row in rows.iter_mut() {
            row.attempts = 7;
        }
    }

    let api = ProgrammableDataApi::new();
    *api.fail_status_with.lock() = Some(BotLogicError::DataApi {
        classification: "rate_limited".into(),
        status_code: Some(429),
        retry_after_secs: None,
        message: "too many requests".into(),
    });

    let worker = BotDataApiStatusWorker::new();
    let sent = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID),
                enabled: true,
                now_utc: t0,
            },
        )
        .await?;
    assert_eq!(sent, 0);
    // Bot-wide cooldown must default to 30s (Retry-After fallback), NOT the row's 3600s backoff.
    assert_eq!(worker.next_allowed_utc(), t0 + ChronoDuration::seconds(30));
    Ok(())
}

#[tokio::test]
async fn status_worker_404_not_found_completes_and_continues_draining() -> TestResult {
    let harness = MockBotHarness::new();
    let db = PathBuf::from("/mock/status_404_drain.db");
    let t0 = test_now();

    for (uid, offset) in [(1111_i64, 0_i64), (2222_i64, 1_i64)] {
        harness
            .data_api_store
            .enqueue_status_transition(
                &db,
                &BotDataApiTelegramTransition {
                    bot_id: TEST_BOT_ID,
                    telegram_user_id: uid,
                    blocked: true,
                    occurred_at_utc: t0 + ChronoDuration::seconds(offset),
                },
            )
            .await?;
    }

    let api = ProgrammableDataApi::new();
    // First call (uid=1111) returns 404 not_found; second call (uid=2222) succeeds.
    *api.fail_status_with.lock() = Some(BotLogicError::DataApi {
        classification: "not_found".into(),
        status_code: Some(404),
        retry_after_secs: None,
        message: "user not found".into(),
    });

    let worker = BotDataApiStatusWorker::new();
    let completed = worker
        .tick(
            &api,
            harness.data_api_store.as_ref(),
            &StatusWorkerTickParams {
                db_path: &db,
                bot_id: TEST_BOT_ID,
                canonical_bot_id: Some(TEST_BOT_ID),
                enabled: true,
                now_utc: t0 + ChronoDuration::seconds(5),
            },
        )
        .await?;

    assert_eq!(completed, 2);
    assert!(
        harness
            .data_api_store
            .status_transitions
            .lock()
            .is_empty(),
        "both 404 not_found and subsequent user transition must be drained in one tick"
    );
    Ok(())
}
