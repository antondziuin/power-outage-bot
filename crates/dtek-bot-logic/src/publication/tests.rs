use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use parking_lot::Mutex;
use serde_json::{json, Value};

use dtek_core::models::{
    BotDataApiBinding, ChannelSubscriptionState, DayMessageState, DtekAddressLookupResult,
    DtekDataApiDataStatus, DtekDataApiRegionSchedule, DtekDataApiSubscription, DtekRegionSnapshot,
    HouseOutageNotificationClaim, HouseOutageObservation, HouseOutageTargetReservation,
    HouseOutageTargetReservationResult, PostAppearanceSettings, ResolvedAddressScheduleAddressStat,
    ResolvedAddressScheduleEntry, ResolvedAddressScheduleSubscriptionStat, ScheduleDeliveryMetric,
    ScheduleDeliveryRecipientSnapshot, ScheduleReminderClaim, ScheduleReminderOccurrence,
};
use dtek_core::time::{local_day_epoch, KYIV_TZ};

use crate::error::{BotLogicError, BotResult};
use crate::outage_text::is_no_outages_notice_content_hash;
use crate::ports::{
    BotPorts, BotRuntimeConfig, InteractiveSyncEnqueueOutcome, InteractiveSyncJob,
    OperationalStoresPort, PostAppearanceLaunchRow, RetentionPruneBatchResult, SendLane,
    TemplateEditorGrantRow, WebAppSubmissionRow,
};
use crate::publication::*;
use crate::state::{BotRuntimeState, MISSING_TELEGRAM_CHAT_PAUSE_ERROR};
use crate::test_doubles::{MockBotHarness, MockOperationalStoresPort, RecordedTelegramCall};

#[test]
fn notification_explains_only_one_verified_boundary_shift() {
    let now = Utc.with_ymd_and_hms(2026, 12, 12, 12, 0, 0).unwrap();
    let notify = |previous: &str, current: &str| {
        let mut details = Vec::new();
        append_schedule_change_detail(
            &mut details,
            local_day_epoch(now.date_naive(), KYIV_TZ),
            Some("Сьогодні"),
            KYIV_TZ,
            Some(previous),
            Some(current),
        );
        build_schedule_change_notification(&ScheduleChangeNotificationInput {
            address_label: "",
            include_address: false,
            previous_group_key: Some("GPV1.1"),
            current_group_key: Some("GPV1.1"),
            group_changed: false,
            schedule_changed: true,
            details: &details,
            now_utc: now,
            tz: KYIV_TZ,
        })
    };
    let old = "відключення: 18:30-20:00";
    let early = notify(old, "відключення: 18:00-20:00");
    assert!(early.contains("Початок на 30 хв раніше — о 18:00 замість 18:30"));
    assert!(early.contains("Стало: 18:00-20:00"));
    let later = notify(old, "відключення: 18:30-21:00");
    assert!(later.contains("Завершення на 1 год пізніше — о 21:00 замість 20:00"));
    for other in [
        "неповний графік; відключення: 18:00-20:00",
        "довідковий графік, чергу не підтверджено; відключення: 18:00-20:00",
        "можливі: 18:00-20:00",
        "відключення: 18:00-20:00; можливі: 21:00-22:00",
        "відключення: 18:00-20:00, 21:00-22:00",
        "відключення: 18:00-21:00",
    ] {
        for text in [notify(old, other), notify(other, old)] {
            assert!(!text.contains("замість"), "{text}");
        }
    }
}

fn sample_config() -> BotRuntimeConfig {
    let mut cfg = BotRuntimeConfig::default();
    cfg.bot.enabled = true;
    cfg.bot.bot_token = "999001:test-token".into();
    cfg.bot.data_directory = "/tmp/dtek-test-data".into();
    cfg.bot.admin_user_ids = vec![9001];
    cfg.bot.region_sources.insert(
        "kyiv".into(),
        "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
    );
    cfg.bot.region_sources.insert(
        "dnipro".into(),
        "https://www.dtek-dnem.com.ua/ua/shutdowns".into(),
    );
    cfg.bot
        .region_affiliations
        .insert("kyiv".into(), "м. Київ".into());
    cfg.bot.fast_regional_publication_enabled = true;
    cfg.bot.fast_regional_publication_site_probe_enabled = true;
    cfg.bot.source_sync_alert_delay_minutes = 0;
    cfg.data_api.enabled = false;
    cfg
}

fn enable_data_api(cfg: &mut BotRuntimeConfig) {
    cfg.data_api.enabled = true;
    cfg.data_api.automatic_bootstrap = false;
    cfg.data_api.base_url = "https://api.example.test".into();
    cfg.data_api.service_token = "svc-secret".into();
}

fn build_24h_time_zone() -> Value {
    let mut tz_obj = serde_json::Map::new();
    for h in 0..24 {
        let start = format!("{h:02}:00");
        let end = format!("{:02}:00", h + 1);
        tz_obj.insert(
            (h + 1).to_string(),
            json!([format!("{h:02}-{:02}", h + 1), start, end]),
        );
    }
    Value::Object(tz_obj)
}

fn build_day_hours(outage_slots: &[usize]) -> Value {
    let mut m = serde_json::Map::new();
    for h in 1..=24 {
        let state = if outage_slots.contains(&h) {
            "no"
        } else {
            "yes"
        };
        m.insert(h.to_string(), Value::String(state.into()));
    }
    Value::Object(m)
}

fn build_schedule_json(
    today_epoch: i64,
    tomorrow_epoch: Option<i64>,
    today_g1_outages: &[usize],
    today_g2_outages: &[usize],
    tomorrow_g1_outages: Option<&[usize]>,
    tomorrow_g2_outages: Option<&[usize]>,
    update_str: &str,
) -> (String, Value) {
    let mut data = serde_json::Map::new();
    data.insert(
        today_epoch.to_string(),
        json!({
            "GPV1.1": build_day_hours(today_g1_outages),
            "GPV2.1": build_day_hours(today_g2_outages),
        }),
    );
    if let Some(tom) = tomorrow_epoch {
        data.insert(
            tom.to_string(),
            json!({
                "GPV1.1": build_day_hours(tomorrow_g1_outages.unwrap_or(&[])),
                "GPV2.1": build_day_hours(tomorrow_g2_outages.unwrap_or(&[])),
            }),
        );
    }
    let val = json!({
        "fact": {
            "today": today_epoch,
            "update": update_str,
            "data": data
        },
        "preset": {
            "time_zone": build_24h_time_zone(),
            "sch_names": {
                "GPV1.1": "Група 1.1",
                "GPV2.1": "Група 2.1"
            }
        }
    });
    (val.to_string(), val)
}

fn make_subscription(id: &str, owner: i64, chat_id: &str) -> ChannelSubscriptionState {
    let mut sub = ChannelSubscriptionState::default();
    sub.subscription_id = id.into();
    sub.owner_user_id = owner;
    sub.channel_chat_id = chat_id.into();
    sub.channel_display_name = "Test Chat".into();
    sub.region_id = "kyiv".into();
    sub.city = "Київ".into();
    sub.street = "Хрещатик".into();
    sub.house = "1".into();
    sub.address_label = "м. Київ, Хрещатик 1".into();
    sub.group_key = Some("GPV1.1".into());
    sub.group_label = Some("Група 1.1".into());
    sub.enabled = true;
    sub.notify_on_schedule_changes = true;
    sub.notify_on_outage_info_changes = true;
    sub.created_at_utc = Utc.with_ymd_and_hms(2026, 6, 1, 6, 0, 0).unwrap();
    sub.updated_at_utc = sub.created_at_utc;
    sub
}

fn register_sub(runtime: &mut BotRuntimeState, sub: &ChannelSubscriptionState) {
    runtime
        .persistent
        .subscriptions
        .insert(sub.subscription_id.clone(), sub.clone());
    runtime.publish_snapshot();
}

// ── 1. PublicationFlow helpers & Target Day Epochs ───────────────────────────

#[test]
fn publication_flow_matches_multi_line_houses_and_disambiguates_labels() {
    let mut line1 = make_subscription("S1", 10, "-1001");
    line1.selected_line_id = "1".into();
    line1.group_key = Some("GPV1.1".into());
    line1.last_confirmed_group_key = Some("GPV1.1".into());

    let mut line2 = make_subscription("S2", 10, "-1001");
    line2.selected_line_id = "2".into();
    line2.group_key = Some("GPV2.1".into());
    line2.last_confirmed_group_key = Some("GPV2.1".into());

    let all = vec![line1.clone(), line2.clone()];

    // Finds line2 even if line number shifted, via confirmed group identity
    let found = find_existing_publication(
        &all,
        &PublicationLookupQuery {
            owner_id: 10,
            chat_id: "-1001",
            thread_id: None,
            region_id: "kyiv",
            city: "Київ",
            street: "Хрещатик",
            house: "1",
            manual_group_key: None,
            all_groups: false,
            line_id: Some("1"),
            selected_group_key: Some("GPV2.1"),
        },
    );
    assert_eq!(found.map(|s| s.subscription_id.as_str()), Some("S2"));

    assert_eq!(sibling_line_publications(&line1, &all).len(), 1);
    assert_eq!(
        publication_notice_label(&line1, Some("GPV1.1"), &all),
        "м. Київ, Хрещатик 1, Група 1.1"
    );
    assert_eq!(publication_button_hint(&line1, &all), "гр. 1.1");

    // When two lines share a group, hint falls back to line number
    let mut line2_same_group = line2.clone();
    line2_same_group.group_key = Some("GPV1.1".into());
    let same_group_all = vec![line1.clone(), line2_same_group];
    assert_eq!(publication_button_hint(&line1, &same_group_all), "лінія 1");
}

#[test]
fn target_day_epochs_skips_empty_tomorrow_before_23_local_and_includes_after() {
    let now_day = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap(); // 15:00 Kyiv
    let now_late = Utc.with_ymd_and_hms(2026, 6, 1, 20, 15, 0).unwrap(); // 23:15 Kyiv
    let today_date = now_day.with_timezone(&KYIV_TZ).date_naive();
    let tomorrow_date = today_date.succ_opt().unwrap();
    let today_ep = local_day_epoch(today_date, KYIV_TZ);
    let tomorrow_ep = local_day_epoch(tomorrow_date, KYIV_TZ);

    let (_, root_empty_tom) = build_schedule_json(
        today_ep,
        Some(tomorrow_ep),
        &[10],
        &[],
        Some(&[]),
        Some(&[]),
        "01.06.2026 15:00",
    );
    assert_eq!(
        resolve_target_day_epochs(&root_empty_tom, KYIV_TZ, now_day),
        vec![today_ep]
    );
    assert_eq!(
        resolve_target_day_epochs(&root_empty_tom, KYIV_TZ, now_late),
        vec![today_ep, tomorrow_ep]
    );

    let (_, root_with_tom) = build_schedule_json(
        today_ep,
        Some(tomorrow_ep),
        &[10],
        &[],
        Some(&[14]),
        Some(&[]),
        "01.06.2026 15:00",
    );
    assert_eq!(
        resolve_target_day_epochs(&root_with_tom, KYIV_TZ, now_day),
        vec![today_ep, tomorrow_ep]
    );
}

// ── 2. Personal & All-Groups Publish, Caption-Only Edit vs Photo Re-render ──

#[test]
fn group_only_schedule_keeps_custom_and_hidden_address_settings() {
    let day = 1_780_261_200;
    let (_, root) = build_schedule_json(day, None, &[11], &[], None, None, "01.06.2026 12:00");
    let mut sub = make_subscription("manual", 42, "42");
    let full = "м. Київ, Група 1.1";
    sub.address_label = full.into();
    sub.manual_group_key = sub.group_key.clone();
    let display = |row: &ChannelSubscriptionState| {
        let caption = dtek_core::display::ScheduleCaptionBuilder::build_for_publication(
            &root,
            "GPV1.1",
            day,
            None,
            &public_address_label(row),
            row.group_label.as_deref(),
            None,
            KYIV_TZ,
            row.post_appearance_settings.as_ref(),
            row.is_group_only(),
        )
        .caption;
        let image = super::flow::schedule_image_address(row, "GPV1.1");
        (caption, image)
    };
    // A manual override at a real house does not make it a group-only subscription.
    let (caption, image) = display(&sub);
    assert!(caption.contains(full));
    assert_eq!(image, full);
    sub.street.clear();
    sub.house.clear();
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_group_line: false,
        image_template_id: "custom".into(),
        custom_image_template_html: Some(
            "<body><!-- {{group}} --><p>{{address}}</p>{{schedule}}</body>".into(),
        ),
        ..Default::default()
    });
    let (caption, image) = display(&sub);
    assert!(caption.contains(full));
    assert_eq!(image, full);
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        custom_address_text: Some("Офіс, Група 1.1".into()),
        ..Default::default()
    });
    let (caption, image) = display(&sub);
    assert!(caption.contains("Офіс, Група 1.1"));
    assert_eq!(image, "Офіс, Група 1.1");
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_address_line: false,
        ..Default::default()
    });
    let (caption, image) = display(&sub);
    assert!(!caption.contains("м. Київ"));
    assert_eq!(caption.matches("Група 1.1").count(), 1);
    assert!(image.is_empty());
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_group_line: false,
        image_template_id: "custom".into(),
        custom_image_template_html: Some(
            "<body><h1>{{group}}</h1><p>{{address}}</p>{{schedule}}</body>".into(),
        ),
        ..Default::default()
    });
    let (caption, image) = display(&sub);
    assert!(caption.contains(full));
    assert_eq!(image, "м. Київ");
    assert_eq!(super::flow::schedule_image_address(&sub, "GPV2.1"), full);
}

#[tokio::test]
async fn group_only_schedule_separates_the_region_without_changing_existing_post_hashes() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let day = local_day_epoch(now.date_naive(), KYIV_TZ);
    let mut sub = make_subscription("group_only", 42, "42");
    sub.city.clear();
    sub.street.clear();
    sub.house.clear();
    sub.region_id = "dnipro".into();
    sub.address_label = "Дніпропетровська обл., Група 18.1".into();
    sub.manual_group_key = Some("GPV18.1".into());
    sub.group_key = sub.manual_group_key.clone();
    sub.group_label = Some("Група 18.1".into());
    register_sub(&mut runtime, &sub);
    let (_, mut root) = build_schedule_json(day, None, &[], &[], None, None, "01.06.2026 12:00");
    root["fact"]["data"][day.to_string()]["GPV18.1"] = build_day_hours(&[15, 16]);
    let json = root.to_string();
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let options = PublishDayOptions {
        current_group_key: Some("GPV18.1"),
        ..PublishDayOptions::default()
    };
    let result = publish_today_and_tomorrow(&ctx, &mut sub, &json, &root, &[day], KYIV_TZ, options)
        .await
        .unwrap();
    assert!(result.main_message_published);
    let calls = harness.telegram.recorded_calls();
    let RecordedTelegramCall::SendPhoto { caption, .. } = &calls[0] else {
        panic!("expected a schedule photo")
    };
    assert_eq!(caption.matches("Група 18.1").count(), 1, "{caption}");
    assert!(caption.contains("Дніпропетровська обл.\n"));
    assert_eq!(
        &*harness.renderer.rendered_labels.lock(),
        &["Дніпропетровська обл."]
    );
    assert_eq!(
        public_address_label(&sub),
        "Дніпропетровська обл., Група 18.1"
    );

    // A cosmetic change must not trigger a re-post or edit after an upgrade.
    let legacy = dtek_core::display::ScheduleCaptionBuilder::build(
        &root,
        "GPV18.1",
        day,
        None,
        &sub.address_label,
        sub.group_label.as_deref(),
        None,
        KYIV_TZ,
        None,
    );
    let state = &sub.day_messages[&day.to_string()];
    assert_eq!(state.content_hash, legacy.content_signature);
    assert_eq!(
        state.caption_hash,
        bind_caption_hash(
            state.message_id,
            &compute_published_caption_hash(&legacy, None, None)
        )
    );

    runtime.drain_commands();
    let result = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &json,
        &root,
        &[day],
        KYIV_TZ,
        PublishDayOptions {
            previous_group_key: Some("GPV18.1"),
            current_group_key: Some("GPV18.1"),
            fresh_outage_info: Some("Інформацію уточнено"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.caption_refreshes.len(), 1);
    assert_eq!(
        result.caption_refreshes[0]
            .caption
            .matches("Група 18.1")
            .count(),
        1
    );
}

#[test]
fn deletion_accepts_missing_messages_but_not_telegram_rejections() {
    use dtek_core::models::TelegramApiResult;

    let deleted = TelegramApiResult::ok(Some(200), None, None);
    assert!(is_delete_message_result_successful(&deleted));
    for (description, expected) in [
        ("Bad Request: message to delete not found", true),
        ("Bad Request: message can't be deleted", false),
        ("Bad Request: not enough rights to delete messages", false),
    ] {
        let body = json!({"ok": false, "description": description}).to_string();
        for (error, response) in [(Some(description.to_owned()), None), (None, Some(body))] {
            let result = TelegramApiResult::failed(Some(400), error, response, false);
            assert_eq!(
                is_delete_message_result_successful(&result),
                expected,
                "{description}"
            );
        }
    }
}

#[tokio::test]
async fn personal_publish_then_caption_only_edit_vs_photo_rerender_with_delete_old() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();

    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap(); // 12:00 Kyiv (not quiet)
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let mut sub = make_subscription("S1", 42, "42");
    sub.delete_old_message_on_schedule_update = true;
    sub.last_outage_info_text = Some("Стабілізаційне відключення".into());
    register_sub(&mut runtime, &sub);

    let (sched_json, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[15, 16],
        &[],
        None,
        None,
        "01.06.2026 12:00",
    );

    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let res1 = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json,
        &sched_root,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            fresh_outage_info: Some("Стабілізаційне відключення"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(res1.success);
    assert!(res1.main_message_published);
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 1);
    runtime.drain_commands();

    let first_msg_id = sub.day_messages[&today_ep.to_string()].message_id;
    assert!(first_msg_id >= 100);

    // 2nd run: same schedule slots, updated outage_info -> NO photo re-render, queues CaptionRefresh!
    sub.last_outage_info_text = Some("Екстрене відключення до 18:00".into());
    register_sub(&mut runtime, &sub);

    let res2 = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json,
        &sched_root,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            previous_group_key: Some("GPV1.1"),
            fresh_outage_info: Some("Екстрене відключення до 18:00"),
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(res2.success);
    assert!(!res2.main_message_published);
    assert_eq!(res2.caption_refreshes.len(), 1);
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 1);

    let expected_target = interactive_sync_target(&sub);
    let refreshed =
        apply_caption_refreshes(&ctx, &mut sub, &res2.caption_refreshes, &expected_target, 0)
            .await
            .unwrap();
    assert_eq!(refreshed, 1);
    runtime.drain_commands();

    let calls_after_edit = harness.telegram.recorded_calls();
    assert!(calls_after_edit.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::EditMessageCaption { message_id, caption, .. }
        if *message_id == first_msg_id && caption.contains("Екстрене відключення")
    )));

    // 3rd run: schedule slots actually changed -> re-renders photo, sends new photo, deletes old message!
    let (sched_json2, sched_root2) = build_schedule_json(
        today_ep,
        None,
        &[15, 16, 17],
        &[],
        None,
        None,
        "01.06.2026 12:30",
    );
    let res3 = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json2,
        &sched_root2,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            previous_group_key: Some("GPV1.1"),
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(res3.success);
    assert!(res3.main_message_published);
    assert!(res3.schedule_changed);
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 2);
    runtime.drain_commands();

    let all_calls = harness.telegram.recorded_calls();
    // A new photo without a fresh operator response must not repeat the old estimate.
    assert!(all_calls
        .iter()
        .rev()
        .find_map(|call| match call {
            RecordedTelegramCall::SendPhoto { caption, .. } => Some(caption),
            _ => None,
        })
        .is_some_and(|caption| !caption.contains("Екстрене відключення")));
    assert!(all_calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::DeleteMessage { message_id, .. } if *message_id == first_msg_id
    )));
}

#[tokio::test]
async fn confirmed_queue_grace_sends_new_hours_without_a_failure_warning() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let day = local_day_epoch(now.date_naive(), KYIV_TZ);
    let mut sub = make_subscription("queued", 42, "42");
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    for (queued, end, publish) in [(false,16,true),(true,16,false),(true,17,true),(true,17,false)] {
        let hours: Vec<_> = (15..=end).collect();
        let (_, mut root) = build_schedule_json(day, None, &hours, &[], None, None, "01.06.2026 12:00");
        if queued {
            root["referenceOnly"] = json!(true);
            root["referenceReason"] = json!("queued_pending");
        }
        let result = publish_today_and_tomorrow(
            &ctx, &mut sub, &root.to_string(), &root, &[day], KYIV_TZ,
            PublishDayOptions {current_group_key: Some("GPV1.1"), ..Default::default()},
        ).await.unwrap();
        assert!(result.success);
        assert_eq!(result.main_message_published, publish);
        assert!(result.caption_refreshes.is_empty());
        runtime.drain_commands();
    }
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 2);
    for call in harness.telegram.recorded_calls() {
        if let RecordedTelegramCall::SendPhoto {caption, ..} = call {
            assert!(!caption.contains("Орієнтовний") && !caption.contains("⚠️"));
        }
    }
    assert!(sub.day_messages[&day.to_string()].schedule_slots_summary.contains("17:00"));
}

#[tokio::test]
async fn reference_grace_preserves_baseline_but_publishes_changed_hours_immediately() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let day = local_day_epoch(now.date_naive(), KYIV_TZ);
    let key = day.to_string();
    let mut sub = make_subscription("grace", 42, "42");
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let mut initial_hash = String::new();
    for (reason, extended, send_photo, edit) in [
        ("", false, true, false),
        ("pending", false, false, false),
        ("", false, false, false),
        ("pending", true, true, false),
        ("pending", true, false, false),
        ("unavailable", true, false, true),
        ("unavailable", true, false, false),
        ("", true, false, true),
        ("pending", true, false, false),
        ("missing_group", true, false, true),
        ("", true, false, true),
    ] {
        let hours: &[usize] = if extended { &[15, 16, 17] } else { &[15, 16] };
        let (_, mut root) =
            build_schedule_json(day, None, hours, &[], None, None, "01.06.2026 12:00");
        if !reason.is_empty() {
            root["referenceOnly"] = json!(true);
            root["referenceReason"] = json!(reason);
        }
        let result = publish_today_and_tomorrow(
            &ctx,
            &mut sub,
            &root.to_string(),
            &root,
            &[day],
            KYIV_TZ,
            PublishDayOptions {
                current_group_key: Some("GPV1.1"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(result.success);
        assert_eq!(result.main_message_published, send_photo, "{reason}");
        assert_eq!(
            result.caption_refreshes.len(),
            usize::from(edit),
            "{reason}"
        );
        if !extended {
            if initial_hash.is_empty() {
                initial_hash.clone_from(&sub.day_messages[&key].content_hash);
            }
            assert_eq!(sub.day_messages[&key].content_hash, initial_hash);
        }
        if edit {
            let caption = &result.caption_refreshes[0].caption;
            match reason {
                "missing_group" => assert!(caption.contains("Оператор не вказав групу")),
                "unavailable" => assert!(caption.contains("Не вдалося оновити дані адреси")),
                _ => assert!(!caption.contains("орієнтовний")),
            }
            let target = interactive_sync_target(&sub);
            assert_eq!(
                apply_caption_refreshes(&ctx, &mut sub, &result.caption_refreshes, &target, 0)
                    .await
                    .unwrap(),
                1
            );
        }
        runtime.drain_commands();
    }
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 2);
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(
            call, RecordedTelegramCall::SendPhoto { caption, .. }
                if caption.contains("Орієнтовний графік групи 1.1") && !caption.contains("Оператор")
        )));
    assert!(sub.day_messages[&key]
        .schedule_slots_summary
        .contains("17:00"));
}

#[tokio::test]
async fn changing_unknown_hours_refreshes_the_image_without_an_outage_alert() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let day = local_day_epoch(now.date_naive(), KYIV_TZ);
    let mut sub = make_subscription("coverage", 42, "42");
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let (_, full) = build_schedule_json(day, None, &[15], &[], None, None, "01.06.2026 12:00");
    for (missing, should_publish) in [
        (Some("20"), true),
        (None, true),
        (Some("20"), true),
        (Some("21"), true),
        (Some("21"), false),
    ] {
        let mut root = full.clone();
        if let Some(hour) = missing {
            root["fact"]["data"][day.to_string()]["GPV1.1"]
                .as_object_mut()
                .unwrap()
                .remove(hour);
        }
        let result = publish_today_and_tomorrow(
            &ctx,
            &mut sub,
            &root.to_string(),
            &root,
            &[day],
            KYIV_TZ,
            PublishDayOptions::default(),
        )
        .await
        .unwrap();
        assert!(result.success);
        assert_eq!(result.main_message_published, should_publish);
        assert!(!result.schedule_changed);
        assert!(result.caption_refreshes.is_empty());
        runtime.drain_commands();
    }
    let calls = harness.telegram.recorded_calls();
    assert_eq!(calls.len(), 4);
    for call in calls {
        assert!(matches!(call, RecordedTelegramCall::SendPhoto {
            disable_notification: true, caption, ..
        } if !caption.contains("Оновлено графік")));
    }
}

#[tokio::test]
async fn regional_text_fallback_identifies_each_day_even_with_hidden_caption_date() {
    let harness = MockBotHarness::new();
    harness.renderer.offline.store(true, Ordering::Relaxed);
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today = local_day_epoch(now.date_naive(), KYIV_TZ);
    let tomorrow = local_day_epoch(now.date_naive().succ_opt().unwrap(), KYIV_TZ);
    let (raw, root) = build_schedule_json(
        today,
        Some(tomorrow),
        &[15],
        &[],
        Some(&[19]),
        Some(&[]),
        "01.06.2026 12:00",
    );
    let mut sub = make_subscription("regional", 55, "-100555");
    sub.is_all_groups_subscription = true;
    sub.group_key = None;
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_date_line: false,
        show_address_line: false,
        show_update_time_line: false,
        ..Default::default()
    });
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let result = publish_all_groups_today_and_tomorrow(
        &ctx,
        &mut sub,
        &raw,
        &root,
        &[today, tomorrow],
        KYIV_TZ,
    )
    .await
    .unwrap();
    assert!(result.success);
    let calls = harness.telegram.recorded_calls();
    assert_eq!(calls.len(), 2);
    for (call, date) in calls.iter().zip(["01.06.2026", "02.06.2026"]) {
        assert!(matches!(call, RecordedTelegramCall::SendText { text, .. }
            if text.contains(date) && text.contains("Група 1.1") && !text.contains("Київ")));
    }
}

#[tokio::test]
async fn corrected_catalog_only_edits_the_existing_regional_caption_once() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let day = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    let (_, mut root) = build_schedule_json(day, None, &[10], &[], None, None, "01.06.2026 12:00");
    root["preset"]["sch_names"]["GPV2.2"] = json!("Стара група");
    let mut sub = make_subscription("S_CORRECT", 55, "-100555");
    sub.is_all_groups_subscription = true;
    sub.group_key = None;
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let json = root.to_string();
    let first =
        publish_all_groups_today_and_tomorrow(&ctx, &mut sub, &json, &root, &[day], KYIV_TZ)
            .await
            .unwrap();
    assert!(first.main_message_published);
    runtime.drain_commands();
    let saved = sub.day_messages.get_mut(&day.to_string()).unwrap();
    let message_id = saved.message_id;
    saved.schedule_slots_summary = "неповний графік".to_string();
    saved.notification_hash = "legacy-partial".to_string();
    register_sub(&mut runtime, &sub);
    harness.telegram.calls.lock().clear();
    for _ in 0..2 {
        let result =
            publish_all_groups_today_and_tomorrow(&ctx, &mut sub, &json, &root, &[day], KYIV_TZ)
                .await
                .unwrap();
        assert!(result.success && !result.main_message_published);
        runtime.drain_commands();
    }
    assert_eq!(
        sub.day_messages[&day.to_string()].schedule_slots_summary,
        "є відключення"
    );
    let calls = harness.telegram.recorded_calls();
    assert!(matches!(calls.as_slice(),
        [RecordedTelegramCall::EditMessageCaption { message_id: id, caption, .. }]
            if *id == message_id && !caption.contains("неповний")));
}

#[tokio::test]
async fn all_groups_publish_and_photo_regeneration_edit_only_vs_fallback() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();

    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    let (sched_json, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[10, 11],
        &[14],
        None,
        None,
        "01.06.2026 12:00",
    );

    let mut sub = make_subscription("S_ALL", 55, "-100555");
    sub.is_all_groups_subscription = true;
    sub.group_key = None;
    register_sub(&mut runtime, &sub);

    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let res = publish_all_groups_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json,
        &sched_root,
        &[today_ep],
        KYIV_TZ,
    )
    .await
    .unwrap();
    assert!(res.success);
    assert!(res.main_message_published);
    runtime.drain_commands();

    let msg_id = sub.day_messages[&today_ep.to_string()].message_id;
    assert!(msg_id > 0);

    // Edit-only photo regeneration edits in-place without sending a new photo
    let counts = regenerate_subscription_day_photos(
        &ctx,
        &mut sub,
        Some(&sched_json),
        Some(&sched_root),
        None,
        KYIV_TZ,
        true,
    )
    .await
    .unwrap();
    assert_eq!(counts.updated, 1);
    assert_eq!(counts.failed, 0);
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::EditPhotoMedia { message_id, file_name, .. }
        if *message_id == msg_id && file_name.starts_with("all-groups-")
    )));
}

// ── 3. Quiet Hours disable_notification ──────────────────────────────────────

#[tokio::test]
async fn quiet_hours_sets_disable_notification_true_during_kyiv_night() {
    use dtek_core::models::QuietHoursRange;

    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();

    let quiet_now = Utc.with_ymd_and_hms(2026, 6, 1, 20, 30, 0).unwrap(); // 23:30 Kyiv -> quiet!
    let today_ep = local_day_epoch(quiet_now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    let (sched_json, sched_root) =
        build_schedule_json(today_ep, None, &[24], &[], None, None, "01.06.2026 23:30");

    let mut sub = make_subscription("S_QUIET", 77, "-100777");
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        quiet_hours_enabled: true,
        quiet_hours_start: 13,
        quiet_hours_end: 15,
        quiet_hours_ranges: vec![
            QuietHoursRange { start: 13, end: 15 },
            QuietHoursRange { start: 22, end: 7 },
        ],
        ..PostAppearanceSettings::default()
    });
    register_sub(&mut runtime, &sub);

    let ctx = PublishContext::new(
        &ports,
        &handle,
        &cfg,
        &cooldowns,
        SendLane::Background,
        quiet_now,
    );
    let res = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json,
        &sched_root,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(res.success);

    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendPhoto { chat_id, disable_notification, .. }
        if chat_id == "-100777" && *disable_notification
    )));
}

// ── 4. No-Outages Advance Notice & Initial Today Notice ──────────────────────

#[tokio::test]
async fn unconfirmed_advance_keeps_its_guard_across_midnight_then_retries_as_today() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    cfg.bot.skip_publish_when_no_outages = true;
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let start = Utc.with_ymd_and_hms(2026, 6, 1, 20, 59, 0).unwrap(); // 23:59 Kyiv
    let day = local_day_epoch(start.date_naive().succ_opt().unwrap(), KYIV_TZ);
    let (wire, root) = build_schedule_json(day, None, &[], &[14], None, None, "01.06.2026 23:59");
    let mut sub = make_subscription("midnight", 42, "42");
    register_sub(&mut runtime, &sub);
    // An accepted response without a usable message ID leaves the result uncertain.
    harness.telegram.next_message_id.store(0, Ordering::SeqCst);
    let ctx = PublishContext::new(
        &ports,
        &handle,
        &cfg,
        &cooldowns,
        SendLane::Background,
        start,
    );
    for (seconds, pending, sends) in [
        (0, false, 1),
        (60, true, 1),
        (600, false, 2),
        (660, false, 2),
    ] {
        let result = publish_today_and_tomorrow(
            &ctx.with_now_utc(start + Duration::seconds(seconds)),
            &mut sub,
            &wire,
            &root,
            &[day],
            KYIV_TZ,
            PublishDayOptions::default(),
        )
        .await
        .unwrap();
        runtime.drain_commands();
        assert_eq!(result.success, seconds != 0);
        assert_eq!(result.has_pending_publish, pending, "t={seconds}");
        assert_eq!(
            harness.telegram.recorded_calls().len(),
            sends,
            "t={seconds}"
        );
    }
    assert!(matches!(
        harness.telegram.recorded_calls().last(),
        Some(RecordedTelegramCall::SendText { text, .. })
            if text.contains("На сьогодні відключень за графіком немає")
    ));
}

#[tokio::test]
async fn chat_cooldown_defers_no_outage_notices_until_scheduled_sync() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    cfg.bot.skip_publish_when_no_outages = true;
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let today = local_day_epoch(now.date_naive(), KYIV_TZ);
    let tomorrow = local_day_epoch(now.date_naive().succ_opt().unwrap(), KYIV_TZ);
    let (wire, root) = build_schedule_json(
        today,
        Some(tomorrow),
        &[],
        &[14],
        Some(&[]),
        Some(&[15]),
        "01.06.2026 13:00",
    );
    let mut sub = make_subscription("cooldown", 42, "42");
    register_sub(&mut runtime, &sub);
    cooldowns
        .start_cooldown(
            "42",
            &dtek_core::models::TelegramApiResult::failed(Some(429), None, None, true),
            now,
            Some(Duration::seconds(30)),
        )
        .await;
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    for (seconds, pending) in [(0, true), (30, false)] {
        let result = publish_today_and_tomorrow(
            &ctx.with_now_utc(now + Duration::seconds(seconds)),
            &mut sub,
            &wire,
            &root,
            &[today, tomorrow],
            KYIV_TZ,
            PublishDayOptions {
                publish_no_outages_today_notice: seconds == 0,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        runtime.drain_commands();
        assert!(result.success);
        assert_eq!(result.has_pending_publish, pending);
        let delivered = if pending { 0 } else { 2 };
        if pending {
            let marker = &sub.day_messages[&today.to_string()];
            assert_eq!(marker.message_id, 0);
            assert!(marker.pending_publish_registered_at_utc.is_none());
            assert!(super::flow::is_pending_initial_no_outages_notice(Some(
                marker
            )));
        } else {
            assert!(sub.day_messages.values().all(|ms| ms.message_id > 0));
        }
        assert_eq!(harness.telegram.recorded_calls().len(), delivered);
    }
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .all(|call| matches!(call, RecordedTelegramCall::SendText { .. })));
}

#[tokio::test]
async fn no_outages_advance_tomorrow_and_initial_today_notices() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    cfg.bot.skip_publish_when_no_outages = true;
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();

    let now = Utc.with_ymd_and_hms(2026, 6, 1, 15, 0, 0).unwrap(); // 18:00 Kyiv
    let today_date = now.with_timezone(&KYIV_TZ).date_naive();
    let tomorrow_date = today_date.succ_opt().unwrap();
    let today_ep = local_day_epoch(today_date, KYIV_TZ);
    let tomorrow_ep = local_day_epoch(tomorrow_date, KYIV_TZ);

    // Group 1.1 has NO outages today or tomorrow, while Group 2.1 HAS outages both days!
    let (sched_json, sched_root) = build_schedule_json(
        today_ep,
        Some(tomorrow_ep),
        &[],
        &[10, 11],
        Some(&[]),
        Some(&[14, 15]),
        "01.06.2026 18:00",
    );

    let mut sub = make_subscription("S_NOOUT", 88, "88");
    sub.delete_old_message_on_schedule_update = true;
    register_sub(&mut runtime, &sub);

    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let res = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json,
        &sched_root,
        &[today_ep, tomorrow_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            publish_no_outages_today_notice: true,
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(res.success);
    assert_eq!(harness.renderer.render_count.load(Ordering::SeqCst), 0);
    runtime.drain_commands();

    assert!(is_no_outages_notice_content_hash(Some(
        &sub.day_messages[&today_ep.to_string()].content_hash
    )));
    assert!(sub.day_messages[&tomorrow_ep.to_string()]
        .advance_no_outages_notification_hash
        .is_some());

    let texts: Vec<String> = harness
        .telegram
        .recorded_calls()
        .into_iter()
        .filter_map(|c| match c {
            RecordedTelegramCall::SendText { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 2);
    assert!(texts
        .iter()
        .any(|t| t.contains("На сьогодні відключень за графіком немає")));
    assert!(texts
        .iter()
        .any(|t| t.contains("Графік на завтра опубліковано — відключень не заплановано")));

    let today_id = sub.day_messages[&today_ep.to_string()].message_id;
    let advance_id = sub.day_messages[&tomorrow_ep.to_string()].message_id;
    assert!(advance_id > 0 && today_id != advance_id);
    let mut replaced = advance_id;
    for (hours, expected_sends) in [(&[12][..], 1), (&[][..], 1), (&[][..], 0)] {
        let (wire, root) = build_schedule_json(
            today_ep,
            Some(tomorrow_ep),
            &[],
            &[10, 11],
            Some(hours),
            Some(&[14, 15]),
            "01.06.2026 18:30",
        );
        let before = harness.telegram.recorded_calls().len();
        let result = publish_today_and_tomorrow(
            &ctx,
            &mut sub,
            &wire,
            &root,
            &[tomorrow_ep],
            KYIV_TZ,
            PublishDayOptions {
                current_group_key: Some("GPV1.1"),
                previous_group_key: Some("GPV1.1"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(result.success);
        runtime.drain_commands();
        let calls = harness.telegram.recorded_calls();
        let sent = calls[before..]
            .iter()
            .filter(|call| {
                matches!(
                    call,
                    RecordedTelegramCall::SendText { .. } | RecordedTelegramCall::SendPhoto { .. }
                )
            })
            .count();
        assert_eq!(sent, expected_sends);
        let deleted: Vec<_> = calls[before..]
            .iter()
            .filter_map(|call| match call {
                RecordedTelegramCall::DeleteMessage { message_id, .. } => Some(*message_id),
                _ => None,
            })
            .collect();
        if expected_sends > 0 {
            assert_eq!(deleted, [replaced]);
            replaced = sub.day_messages[&tomorrow_ep.to_string()].message_id;
        } else {
            assert!(deleted.is_empty());
        }
        assert_eq!(sub.day_messages[&today_ep.to_string()].message_id, today_id);
    }
}

// ── 5. Regional Watch Fan-out, Per-Chat 3s/12rpm Throttle & Delivery Metrics ─

#[tokio::test]
async fn regional_watch_fanout_throttles_per_chat_and_records_delivery_metrics() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let (mut runtime, handle) = BotRuntimeState::new();

    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let t1 = t0 + Duration::seconds(60);
    let today_ep = local_day_epoch(t0.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    // Two confirmed subscriptions in the same chat to test 3s per-chat spacing!
    let mut sub1 = make_subscription("S1", 10, "-1001");
    let mut sub2 = make_subscription("S2", 10, "-1001");
    sub2.house = "2".into();
    sub2.address_label = "м. Київ, Хрещатик 2".into();

    // Seed an already-published day state (future afternoon slot) so regional pass considers them eligible
    let initial_day = DayMessageState {
        day_epoch: today_ep,
        message_id: 50,
        published_group_key: "GPV1.1".into(),
        notification_hash: "old-hash".into(),
        schedule_slots_summary: "відключення: 15:00-16:00".into(),
        ..DayMessageState::default()
    };
    sub1.day_messages
        .insert(today_ep.to_string(), initial_day.clone());
    sub2.day_messages.insert(today_ep.to_string(), initial_day);
    register_sub(&mut runtime, &sub1);
    register_sub(&mut runtime, &sub2);

    let mut coord = RegionalWatchCoordinator::new();
    coord.refresh_probe_keys(&handle, &cfg, t0);
    coord.record_regular_confirmation(ConfirmedRegularPublication {
        subscription_id: "S1".into(),
        target: interactive_sync_target(&sub1),
        owner_revision: 0,
        group_key: "GPV1.1".into(),
        use_api: false,
        data_obtained_at_utc: t0,
        source_updated_at: None,
    });
    coord.record_regular_confirmation(ConfirmedRegularPublication {
        subscription_id: "S2".into(),
        target: interactive_sync_target(&sub2),
        owner_revision: 0,
        group_key: "GPV1.1".into(),
        use_api: false,
        data_obtained_at_utc: t0,
        source_updated_at: None,
    });

    let key = RegionalWatchCoordinator::regional_key("kyiv", false);

    // Seed baseline (slot 16 = 15:00-16:00 Kyiv, future relative to 12:00 Kyiv)
    let (v1_json, _) =
        build_schedule_json(today_ep, None, &[16], &[], None, None, "01.06.2026 12:00");
    let snap1 = DtekRegionSnapshot::ok(v1_json, HashMap::new(), None, None);
    coord
        .observe_regional_probe_result(
            &ports,
            &handle,
            &cfg,
            &RegionalProbeObservation {
                key: &key,
                snapshot: &snap1,
                now_utc: t0,
                reconcile_hint: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(coord.pending_pass_count(), 0);

    // Changed future schedule at t1 (15:00-18:00 Kyiv) -> queues pass with S1 & S2
    let (v2_json, _) = build_schedule_json(
        today_ep,
        None,
        &[16, 17, 18],
        &[],
        None,
        None,
        "01.06.2026 12:01",
    );
    let snap2 = DtekRegionSnapshot::ok(v2_json, HashMap::new(), None, None);
    coord
        .observe_regional_probe_result(
            &ports,
            &handle,
            &cfg,
            &RegionalProbeObservation {
                key: &key,
                snapshot: &snap2,
                now_utc: t1,
                reconcile_hint: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(coord.pending_pass_count(), 1);

    // First slice at t1: publishes S1, throttles S2 by 3s because same chat!
    let worked = coord
        .run_regional_publication_slice(&ports, &handle, &cfg, t1)
        .await
        .unwrap();
    assert!(worked);
    runtime.drain_commands();
    assert_eq!(coord.pending_pass_count(), 1);
    assert!(coord.try_get_regional_chat_delay("-1001", t1).is_some());

    // After 4s, spacing clears and S2 publishes, completing the pass!
    let t2 = t1 + Duration::seconds(4);
    let worked2 = coord
        .run_regional_publication_slice(&ports, &handle, &cfg, t2)
        .await
        .unwrap();
    assert!(worked2);
    runtime.drain_commands();
    assert_eq!(coord.pending_pass_count(), 0);

    // Delivery metrics were saved (pending + completed)
    let metrics = harness.ops_store.delivery_metrics.lock().clone();
    assert!(metrics
        .iter()
        .any(|m| m.status == "completed" && m.delivered == 2));

    // Verify 12 sends/min hard cap
    for i in 0..10 {
        coord.record_chat_sends("-1001", 1, t2 + Duration::milliseconds(i * 10));
    }
    assert!(coord.is_chat_at_minute_limit("-1001", t2 + Duration::seconds(1)));
}

// ── 6. Schedule Reminders: Claim, Re-verify, Send, Ack & Dedup ───────────────

#[tokio::test]
async fn schedule_reminders_claims_sends_acks_and_deduplicates() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(999_001);

    // 11:45 Kyiv (08:45 UTC) -> outage starts at 12:00 Kyiv (slot 13 = 12:00-13:00), reminder = 15m -> due NOW!
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 8, 45, 10).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let mut sub = make_subscription("S_REM", 501, "501");
    sub.street = String::new();
    sub.house = String::new();
    sub.manual_group_key = Some("GPV1.1".into());
    sub.reminder_minutes = 15;
    register_sub(&mut runtime, &sub);

    // Populate Data API region schedule for dtek-kyiv
    let (_, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[13, 14],
        &[],
        None,
        None,
        "01.06.2026 11:40",
    );
    harness.data_api.regions.lock().insert(
        "dtek-kyiv".into(),
        DtekDataApiRegionSchedule {
            source_id: "dtek-kyiv".into(),
            region: "kyiv".into(),
            affiliation: "м. Київ".into(),
            source_url: "https://example.test".into(),
            snapshot_id: 10,
            observed_at: now.to_rfc3339(),
            last_checked_at: Some(now.to_rfc3339()),
            schedule_source: None,
            is_stale: false,
            fact: sched_root["fact"].clone(),
            preset: sched_root["preset"].clone(),
            messages: Value::Null,
        },
    );

    let out1 = run_schedule_reminder_tick(&ports, &handle, &cfg, &cooldowns, now)
        .await
        .unwrap();
    assert_eq!(out1.sent, 1);

    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, lane, .. }
        if chat_id == "501" && *lane == SendLane::Background && text.contains("За 15 хв")
    )));

    // Second tick at same time: already acknowledged -> deduplicated, 0 new sends!
    let out2 = run_schedule_reminder_tick(&ports, &handle, &cfg, &cooldowns, now)
        .await
        .unwrap();
    assert_eq!(out2.sent, 0);
}

// ── 7. House Outage Notifications: Emergency Filter, Sibling Dedup & Delivery ─

fn house_observation(now: DateTime<Utc>, kind: &str, sub_type: &str) -> DtekDataApiSubscription {
    DtekDataApiSubscription {
        id: 77,
        user_subscription_id: 77,
        address_id: Some("addr-77".into()),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "Хрещатик".into(),
        building: "1".into(),
        label: "Хрещатик 1".into(),
        enabled: true,
        monitoring_active: true,
        is_stale: false,
        last_checked_at: Some(now.to_rfc3339()),
        data_status: Some(DtekDataApiDataStatus {
            status: "current".into(),
            ..DtekDataApiDataStatus::default()
        }),
        state: Some(json!({
            "address_available": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "Хрещатик",
                "building": "1"
            },
            "outage": {
                "reported": kind != "none",
                "kind": kind,
                "reason": sub_type,
                "sub_type": sub_type,
                "start_text": "10:00",
                "end_text": "14:00"
            }
        })),
        ..DtekDataApiSubscription::default()
    }
}

#[tokio::test]
async fn house_outage_respects_emergency_filter_and_deduplicates_after_ack() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();

    let mut sub = make_subscription("S_HO", 601, "601");
    sub.notify_on_outage_info_changes = true;
    sub.dtek_outage_emergency_only = true;
    register_sub(&mut runtime, &sub);

    let coord = HouseOutageCoordinator::new();
    let expected_target = interactive_sync_target(&sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);

    // 1. Planned outage filtered out when dtek_outage_emergency_only = true
    let planned = house_observation(now, "planned", "Планові роботи");
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(601, vec![planned.clone()]);
    let ok_planned =
        process_house_outage_notification(&coord, &ctx, &sub, &planned, &expected_target, None)
            .await
            .unwrap();
    assert!(ok_planned);
    assert!(harness.telegram.recorded_calls().is_empty());

    // 2. Emergency outage passes filter and sends Ukrainian alert
    let emergency = house_observation(now, "emergency", "Екстрені відключення");
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(601, vec![emergency.clone()]);
    let ok_emerg = process_house_outage_notification(
        &coord,
        &ctx,
        &sub,
        &emergency,
        &expected_target,
        Some(5),
    )
    .await
    .unwrap();
    assert!(ok_emerg);
    assert_eq!(harness.telegram.recorded_calls().len(), 1);
    assert!(matches!(
        &harness.telegram.recorded_calls()[0],
        RecordedTelegramCall::SendText { chat_id, text, lane, .. }
        if chat_id == "601" && *lane == SendLane::Background && text.contains("Екстрені відключення")
    ));

    // 3. Re-processing identical emergency observation is deduplicated!
    let ok_dup = process_house_outage_notification(
        &coord,
        &ctx,
        &sub,
        &emergency,
        &expected_target,
        Some(6),
    )
    .await
    .unwrap();
    assert!(ok_dup);
    assert_eq!(harness.telegram.recorded_calls().len(), 1);
}

#[tokio::test]
async fn house_outage_sound_follows_the_incident_through_clearance() {
    use crate::adapters::{SqliteBotStateStoreAdapter, SqliteOperationalStoresAdapter};
    use crate::ports::BotStateStorePort;

    // The real outbox preserves the preceding incident; the in-memory mock does not.
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    cfg.bot.data_directory = dir.path().to_string_lossy().into_owned();
    let harness = MockBotHarness::new();
    let mut ports = harness.ports();
    ports.ops_store = Arc::new(SqliteOperationalStoresAdapter::default());
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let mut sub = make_subscription("house_sound", 601, "601");
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        emergency_sound_enabled: false,
        emergency_delete_minutes: 15,
        ..Default::default()
    });
    register_sub(&mut runtime, &sub);
    SqliteBotStateStoreAdapter::new()
        .save_state(&cfg.state_db_path(), &runtime.persistent)
        .await
        .unwrap();
    let min_sent = Utc::now();
    let coord = HouseOutageCoordinator::new();
    let target = interactive_sync_target(&sub);
    for (index, (kind, reason, muted)) in [
        ("emergency", "Аварійне відключення", true),
        ("none", "", true),
        ("planned", "Планові роботи", false),
        ("none", "", false),
    ]
    .into_iter()
    .enumerate()
    {
        let at = now + Duration::minutes(index as i64 * 10);
        let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, at);
        let personal = house_observation(at, kind, reason);
        harness
            .data_api
            .subscriptions
            .lock()
            .insert(601, vec![personal.clone()]);
        assert!(
            process_house_outage_notification(&coord, &ctx, &sub, &personal, &target, None)
                .await
                .unwrap()
        );
        let calls = harness.telegram.recorded_calls();
        assert_eq!(calls.len(), index + 1);
        assert!(
            matches!(&calls[index],
                RecordedTelegramCall::SendText { disable_notification, .. }
                if *disable_notification == muted
            ),
            "wrong sound on incident step {index}"
        );
    }
    let bot_id = crate::data_api::resolve_data_api_bot_id(handle.bot_user_id(), &cfg.bot.bot_token);
    // A new worker resumes both emergency timers, never planned outages.
    ports.ops_store = Arc::new(SqliteOperationalStoresAdapter::default());
    let store = ports.ops_store.notice_expiry_store().unwrap();
    let db = cfg.state_db_path();
    let later = Utc::now() + Duration::minutes(16);
    assert!(store
        .due_expiries(&db, bot_id, min_sent + Duration::minutes(14))
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .due_expiries(&db, bot_id + 1, later)
        .await
        .unwrap()
        .is_empty());
    let jobs = store.due_expiries(&db, bot_id, later).await.unwrap();
    assert_eq!(jobs.len(), 2);
    // A JSON flood wait takes precedence over the HTTP status. Keep the
    // rejected job for retry and leave the second job untouched this tick.
    harness
        .telegram
        .delete_results
        .lock()
        .push_back(dtek_core::models::TelegramApiResult::failed(
            Some(400),
            None,
            Some(r#"{"ok":false,"error_code":429,"parameters":{"retry_after":90}}"#.into()),
            false,
        ));
    super::house_outages::expire_notices(&ports, &cfg, bot_id, later)
        .await
        .unwrap();
    let retry = later + Duration::seconds(90);
    let ready = store
        .due_expiries(&db, bot_id, retry - Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].message_id, jobs[1].message_id);
    assert_eq!(
        store.due_expiries(&db, bot_id, retry).await.unwrap().len(),
        2
    );
    for _ in 0..2 {
        super::house_outages::expire_notices(&ports, &cfg, bot_id, retry)
            .await
            .unwrap();
    }
    let deleted: Vec<_> = harness
        .telegram
        .recorded_calls()
        .iter()
        .filter_map(|call| match call {
            RecordedTelegramCall::DeleteMessage {
                chat_id,
                message_id,
            } if chat_id == "601" => Some(*message_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        deleted,
        [jobs[0].message_id, jobs[1].message_id, jobs[0].message_id]
    );
    assert!(store
        .due_expiries(&db, bot_id, retry)
        .await
        .unwrap()
        .is_empty());
}

// ── 8. Interactive Sync Queue Lifecycle & Retry Exhaustion ───────────────────

#[tokio::test]
async fn interactive_sync_queues_deduplicates_executes_and_retries_on_failure() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let sub = make_subscription("S_SYNC", 701, "701");
    register_sub(&mut runtime, &sub);

    // Enqueue and verify duplicate rejection
    let sync_req = InteractiveSyncRequest {
        reply_chat_id: 701,
        owner_user_id: 701,
        subscription_id: Some("S_SYNC"),
        initial_publication: false,
        kind: "manual",
        previous_group_key: None,
    };
    let msg1 = queue_interactive_sync(&ports, &handle, &cfg, &sync_req)
        .await
        .unwrap();
    assert_eq!(msg1, "Перевірку додано до черги. Повідомлю результат.");

    let msg2 = queue_interactive_sync(&ports, &handle, &cfg, &sync_req)
        .await
        .unwrap();
    assert_eq!(msg2, "Перевірка вже в черзі або виконується.");

    // Configure collector snapshot with valid schedule + address result
    let (sched_json, _) = build_schedule_json(
        today_ep,
        None,
        &[15, 16],
        &[],
        None,
        None,
        "01.06.2026 12:00",
    );
    let mut addr_results = HashMap::new();
    addr_results.insert(
        "S_SYNC".into(),
        DtekAddressLookupResult {
            success: true,
            group_key: Some("GPV1.1".into()),
            group_label: Some("Група 1.1".into()),
            ..DtekAddressLookupResult::default()
        },
    );
    harness.collector.snapshots.lock().insert(
        "kyiv".into(),
        DtekRegionSnapshot::ok(sched_json, addr_results, None, None),
    );

    let ran = run_interactive_sync_tick(&ports, &handle, &cfg, &cooldowns, now)
        .await
        .unwrap();
    assert!(ran);
    runtime.drain_commands();

    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, lane, .. }
        if chat_id == "701" && *lane == SendLane::Interactive && text.contains("Перевірку графіків завершено.")
    )));

    // After the first photos, keep the exact owner's settings within reach.
    let initial = InteractiveSyncRequest {
        kind: "initial",
        initial_publication: true,
        ..sync_req
    };
    queue_interactive_sync(&ports, &handle, &cfg, &initial)
        .await
        .unwrap();
    assert!(run_interactive_sync_tick(&ports, &handle, &cfg, &cooldowns, now)
        .await
        .unwrap());
    runtime.drain_commands();
    assert!(matches!(
        harness.telegram.recorded_calls().last(),
        Some(RecordedTelegramCall::SendInlineKeyboard { chat_id: 701, text, rows })
            if text.contains("Налаштування завершено") && !text.contains("Група: Група")
                && matches!(&rows[0][..], [
                    crate::ports::InlineButton::Callback { data: schedule, .. },
                    crate::ports::InlineButton::Callback { data: settings, .. }
                ] if schedule == "manage:schedule:S_SYNC|0" && settings == "manage:open:S_SYNC|0")
    ));

    // Verify retry up to 2 times (3 total attempts) when collector fails
    harness.collector.snapshots.lock().clear();
    let _ = queue_interactive_sync(&ports, &handle, &cfg, &sync_req)
        .await
        .unwrap();
    for attempt in 0..3 {
        let processed = run_interactive_sync_tick(&ports, &handle, &cfg, &cooldowns, now)
            .await
            .unwrap();
        assert!(processed, "attempt {attempt} should claim job");
    }
    // Queue is now empty after 3rd attempt and final error message was sent
    assert!(
        !run_interactive_sync_tick(&ports, &handle, &cfg, &cooldowns, now)
            .await
            .unwrap()
    );
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, lane, .. }
        if chat_id == "701" && *lane == SendLane::Interactive && text.contains("Не вдалося завершити перевірку")
    )));
}

// ── 9. Blocked 403 / Missing Chat & Source Sync Admin Alerts ─────────────────

#[tokio::test]
async fn scheduled_sync_handles_missing_chat_and_source_failure_recovery_admin_alerts() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let sub = make_subscription("S_SRC", 801, "-100801");
    register_sub(&mut runtime, &sub);

    // 1. Collector fails -> records source error and sends admin failure alert (delay = 0)
    let mut scheduler = AddressSyncScheduler::new();
    let rep1 = run_scheduled_sync_tick(&ports, &handle, &cfg, &cooldowns, &mut scheduler, now)
        .await
        .unwrap();
    assert!(rep1.batch_ran);
    assert_eq!(rep1.failed, 1);
    runtime.drain_commands();

    assert!(runtime.persistent.source_sync_regions["kyiv"].is_unavailable);

    // Flush alerts delivers admin outage alert
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let sent_alerts = flush_source_sync_alerts(&ctx).await.unwrap();
    assert_eq!(sent_alerts, 1);
    runtime.drain_commands();
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, .. }
        if chat_id == "9001" && text.contains("Джерело не надає графік")
    )));

    // 2. Telegram reports chat not found -> pauses subscription and notifies owner!
    harness
        .telegram
        .fail_chats_not_found
        .lock()
        .push("-100801".into());
    let (sched_json, _) =
        build_schedule_json(today_ep, None, &[15], &[], None, None, "01.06.2026 12:05");
    let mut addr_results = HashMap::new();
    addr_results.insert(
        "S_SRC".into(),
        DtekAddressLookupResult {
            success: true,
            group_key: Some("GPV1.1".into()),
            group_label: Some("Група 1.1".into()),
            ..DtekAddressLookupResult::default()
        },
    );
    harness.collector.snapshots.lock().insert(
        "kyiv".into(),
        DtekRegionSnapshot::ok(sched_json, addr_results, None, None),
    );

    let t_next = now + Duration::minutes(10);
    let _ = run_scheduled_sync_tick(&ports, &handle, &cfg, &cooldowns, &mut scheduler, t_next)
        .await
        .unwrap();
    runtime.drain_commands();

    let updated = &runtime.persistent.subscriptions["S_SRC"];
    assert!(!updated.enabled);
    assert_eq!(
        updated.last_sync_error.as_deref(),
        Some(MISSING_TELEGRAM_CHAT_PAUSE_ERROR)
    );
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, .. }
        if chat_id == "801" && text.contains("Telegram не знаходить чат або канал")
    )));
}

// ── 10. Resolved Schedule 7-Day Retention Adaptive Batching ──────────────────

struct ScriptedRetentionOpsStore {
    inner: MockOperationalStoresPort,
    responses: Mutex<VecDeque<RetentionPruneBatchResult>>,
    observed_batch_sizes: Mutex<Vec<usize>>,
}

impl ScriptedRetentionOpsStore {
    fn new(responses: Vec<RetentionPruneBatchResult>) -> Self {
        Self {
            inner: MockOperationalStoresPort::default(),
            responses: Mutex::new(responses.into()),
            observed_batch_sizes: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl OperationalStoresPort for ScriptedRetentionOpsStore {
    async fn enqueue_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
    ) -> BotResult<InteractiveSyncEnqueueOutcome> {
        self.inner.enqueue_interactive_sync(db_path, job).await
    }
    async fn recover_interactive_sync(&self, db_path: &Path) -> BotResult<()> {
        self.inner.recover_interactive_sync(db_path).await
    }
    async fn claim_interactive_sync(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<InteractiveSyncJob>> {
        self.inner.claim_interactive_sync(db_path).await
    }
    async fn finish_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
        retry: bool,
    ) -> BotResult<()> {
        self.inner
            .finish_interactive_sync(db_path, job, retry)
            .await
    }
    async fn observe_and_claim_reminder(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        occurrences: &[ScheduleReminderOccurrence],
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ScheduleReminderClaim>> {
        self.inner
            .observe_and_claim_reminder(
                db_path,
                publication_id,
                target_fingerprint,
                occurrences,
                now_utc,
            )
            .await
    }
    async fn acknowledge_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
    ) -> BotResult<()> {
        self.inner.acknowledge_reminder(db_path, claim).await
    }
    async fn retry_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.inner
            .retry_reminder(db_path, claim, retry_at_utc)
            .await
    }
    async fn observe_and_claim_house_outage(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        observation: Option<&HouseOutageObservation>,
        enabled: bool,
        now_utc: DateTime<Utc>,
        emergency_only: bool,
        notify_restoration_time_changes: bool,
    ) -> BotResult<Option<HouseOutageNotificationClaim>> {
        self.inner
            .observe_and_claim_house_outage(
                db_path,
                publication_id,
                target_fingerprint,
                observation,
                enabled,
                now_utc,
                emergency_only,
                notify_restoration_time_changes,
            )
            .await
    }
    async fn reserve_house_outage_target(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        now_utc: DateTime<Utc>,
    ) -> BotResult<HouseOutageTargetReservationResult> {
        self.inner
            .reserve_house_outage_target(db_path, claim, now_utc)
            .await
    }
    async fn acknowledge_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        expiry: Option<dtek_storage::house_outage_notifications::NoticeExpiry>,
    ) -> BotResult<()> {
        self.inner
            .acknowledge_house_outage(db_path, claim, expiry)
            .await
    }
    async fn acknowledge_house_outage_sibling(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
    ) -> BotResult<()> {
        self.inner
            .acknowledge_house_outage_sibling(db_path, claim)
            .await
    }
    async fn retry_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.inner
            .retry_house_outage(db_path, claim, retry_at_utc)
            .await
    }
    async fn save_delivery_metric(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
    ) -> BotResult<()> {
        self.inner.save_delivery_metric(db_path, metric).await
    }
    async fn load_recent_delivery_metrics(
        &self,
        db_path: &Path,
        limit: usize,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>> {
        self.inner
            .load_recent_delivery_metrics(db_path, limit)
            .await
    }
    async fn load_delivery_diagnostics(
        &self,
        db_path: &Path,
        source_key: &str,
        update_id: &str,
    ) -> BotResult<Vec<ScheduleDeliveryRecipientSnapshot>> {
        self.inner
            .load_delivery_diagnostics(db_path, source_key, update_id)
            .await
    }
    async fn has_active_post_appearance_launch(
        &self,
        db_path: &Path,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        self.inner
            .has_active_post_appearance_launch(db_path, now_utc)
            .await
    }
    async fn issue_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
        fingerprint: &str,
        expires_at_utc: DateTime<Utc>,
        message_id: Option<i32>,
    ) -> BotResult<Option<i32>> {
        self.inner
            .issue_post_appearance_launch(
                db_path,
                user_id,
                subscription_id,
                launch_id,
                fingerprint,
                expires_at_utc,
                message_id,
            )
            .await
    }
    async fn read_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
    ) -> BotResult<Option<PostAppearanceLaunchRow>> {
        self.inner
            .read_post_appearance_launch(db_path, user_id, subscription_id)
            .await
    }
    async fn consume_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
    ) -> BotResult<()> {
        self.inner
            .consume_post_appearance_launch(db_path, user_id, subscription_id, launch_id)
            .await
    }
    async fn cancel_owner_post_appearance_launches(
        &self,
        db_path: &Path,
        user_id: i64,
    ) -> BotResult<Vec<i32>> {
        self.inner
            .cancel_owner_post_appearance_launches(db_path, user_id)
            .await
    }
    async fn issue_template_editor_grant(
        &self,
        db_path: &Path,
        owner_user_id: i64,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<String> {
        self.inner
            .issue_template_editor_grant(db_path, owner_user_id, subscription_id, now_utc)
            .await
    }
    async fn find_template_editor_grant_by_hash(
        &self,
        db_path: &Path,
        token_hash: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<TemplateEditorGrantRow>> {
        self.inner
            .find_template_editor_grant_by_hash(db_path, token_hash, now_utc)
            .await
    }
    async fn read_pending_webapp_submissions(
        &self,
        inbox_db_path: &Path,
        now_utc: DateTime<Utc>,
        limit: usize,
    ) -> BotResult<Vec<WebAppSubmissionRow>> {
        self.inner
            .read_pending_webapp_submissions(inbox_db_path, now_utc, limit)
            .await
    }
    async fn complete_webapp_submission(
        &self,
        inbox_db_path: &Path,
        user_id: i64,
        launch_id: &str,
        success: bool,
        message: &str,
        completed_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.inner
            .complete_webapp_submission(
                inbox_db_path,
                user_id,
                launch_id,
                success,
                message,
                completed_at_utc,
            )
            .await
    }
    async fn append_resolved_schedule(
        &self,
        audit_db_path: &Path,
        entry: &ResolvedAddressScheduleEntry,
    ) -> BotResult<()> {
        self.inner
            .append_resolved_schedule(audit_db_path, entry)
            .await
    }
    async fn load_recent_resolved_schedules(
        &self,
        audit_db_path: &Path,
        limit: usize,
        subscription_key: Option<&str>,
    ) -> BotResult<Vec<ResolvedAddressScheduleEntry>> {
        self.inner
            .load_recent_resolved_schedules(audit_db_path, limit, subscription_key)
            .await
    }
    async fn load_resolved_subscription_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleSubscriptionStat>> {
        self.inner
            .load_resolved_subscription_stats(audit_db_path)
            .await
    }
    async fn load_resolved_address_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleAddressStat>> {
        self.inner.load_resolved_address_stats(audit_db_path).await
    }
    async fn prune_resolved_schedule_history_batch(
        &self,
        _audit_db_path: &Path,
        _cutoff_utc: DateTime<Utc>,
        _after_entry_id: i64,
        _after_payload_hash: Option<&str>,
        batch_size: usize,
    ) -> BotResult<RetentionPruneBatchResult> {
        self.observed_batch_sizes.lock().push(batch_size);
        Ok(self
            .responses
            .lock()
            .pop_front()
            .unwrap_or(RetentionPruneBatchResult {
                reached_end: true,
                ..RetentionPruneBatchResult::default()
            }))
    }
    async fn load_community_forum_config(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<crate::ports::CommunityForumConfig>> {
        self.inner.load_community_forum_config(db_path).await
    }
    async fn save_community_forum_config(
        &self,
        db_path: &Path,
        config: &crate::ports::CommunityForumConfig,
    ) -> BotResult<()> {
        self.inner.save_community_forum_config(db_path, config).await
    }
}

#[tokio::test]
async fn retention_adapts_batch_size_and_rejects_same_audit_and_state_path() {
    let harness = MockBotHarness::new();
    let scripted = Arc::new(ScriptedRetentionOpsStore::new(vec![
        RetentionPruneBatchResult {
            deleted_rows: 100,
            deleted_payloads: 10,
            next_entry_id: 100,
            next_payload_hash: None,
            reached_end: false,
            deferred: false,
            budget_exceeded: true, // halves 500 -> 250
        },
        RetentionPruneBatchResult {
            deleted_rows: 80,
            deleted_payloads: 5,
            next_entry_id: 180,
            next_payload_hash: None,
            reached_end: false,
            deferred: false,
            budget_exceeded: false, // grows 250 + 25 -> 275
        },
        RetentionPruneBatchResult {
            deleted_rows: 20,
            deleted_payloads: 2,
            next_entry_id: 200,
            next_payload_hash: None,
            reached_end: true, // grows 275 + 27 -> 302 and stops
            deferred: false,
            budget_exceeded: false,
        },
    ]));

    let mut ports: BotPorts = harness.ports();
    ports.ops_store = Arc::clone(&scripted) as Arc<dyn OperationalStoresPort>;

    let mut cfg = sample_config();
    cfg.bot.resolved_schedule_retention_enabled = true;
    cfg.bot.resolved_schedule_retention_batch_size = 500;
    let now = Utc.with_ymd_and_hms(2026, 6, 10, 0, 0, 0).unwrap();

    let mut ret_state = ResolvedScheduleRetentionState::default();
    let outcome = run_resolved_schedule_retention_tick(&ports, &cfg, &mut ret_state, now)
        .await
        .unwrap();

    assert_eq!(outcome.batches_executed, 3);
    assert_eq!(outcome.deleted_rows, 200);
    assert_eq!(outcome.deleted_payloads, 17);
    assert!(outcome.reached_end);
    assert_eq!(outcome.adaptive_batch_size, 302);
    assert_eq!(*scripted.observed_batch_sizes.lock(), vec![500, 250, 275]);
    assert!(ret_state.cycle_cutoff.is_none());

    // Guard: audit_db_path == state_db_path fails closed!
    cfg.bot.resolved_address_schedule_database_file_name = cfg.bot.state_database_file_name.clone();
    let err = run_resolved_schedule_retention_tick(&ports, &cfg, &mut ret_state, now).await;
    assert!(err.is_err());
    let _ = PathBuf::from(&cfg.bot.data_directory);
}

// ── 11. Additional Edge-Case & Integration Tests ─────────────────────────────

#[test]
fn schedule_version_stamp_parses_oe_and_dtek_and_ignores_mykolaiv_and_future() {
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();

    let dtek_root = json!({ "fact": { "update": "01.06.2026 12:30" } });
    let dtek_stamp = read_schedule_version_stamp(
        &dtek_root,
        Some("https://www.dtek-kem.com.ua/ua/shutdowns"),
        KYIV_TZ,
        now,
    );
    assert_eq!(
        dtek_stamp,
        Some(Utc.with_ymd_and_hms(2026, 6, 1, 9, 30, 0).unwrap())
    );

    // Mykolaiv always returns None
    assert_eq!(
        read_schedule_version_stamp(
            &dtek_root,
            Some("https://off.energy.mk.ua/api/v2/schedule/active"),
            KYIV_TZ,
            now,
        ),
        None
    );

    // OE metadata requires explicit UTC offset
    let oe_ok = json!({
        "preset": {
            "schedule_source": {
                "name": "OE_OUTAGE_DATA",
                "updated_at": "2026-06-01T09:45:00+00:00"
            }
        }
    });
    assert_eq!(
        read_schedule_version_stamp(&oe_ok, Some("https://example.test"), KYIV_TZ, now),
        Some(Utc.with_ymd_and_hms(2026, 6, 1, 9, 45, 0).unwrap())
    );

    let mut eos = oe_ok.clone();
    eos["preset"]["schedule_source"]["name"] = json!("eos_ua");
    assert_eq!(
        read_schedule_version_stamp(&eos, None, KYIV_TZ, now),
        Some(Utc.with_ymd_and_hms(2026, 6, 1, 9, 45, 0).unwrap())
    );

    let oe_no_offset = json!({
        "preset": {
            "schedule_source": {
                "name": "OE_OUTAGE_DATA",
                "updated_at": "2026-06-01T09:45:00"
            }
        }
    });
    assert_eq!(
        read_schedule_version_stamp(&oe_no_offset, Some("https://example.test"), KYIV_TZ, now),
        None
    );

    // Far-future timestamp (> +1 day) rejected
    let far_future = json!({ "fact": { "update": "05.06.2026 12:30" } });
    assert_eq!(
        read_schedule_version_stamp(&far_future, Some("https://example.test"), KYIV_TZ, now),
        None
    );
}

#[tokio::test]
async fn blocked_403_failure_marks_recipient_blocked_and_transitions_state() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let mut sub = make_subscription("S_BLK", 4030, "4030");
    register_sub(&mut runtime, &sub);
    harness.telegram.fail_chats_403.lock().push("4030".into());

    let (sched_json, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[15, 16],
        &[],
        None,
        None,
        "01.06.2026 12:00",
    );
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let res = publish_today_and_tomorrow(
        &ctx,
        &mut sub,
        &sched_json,
        &sched_root,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(!res.success);
    let failure = res.telegram_failure.expect("expected 403 failure");
    let handled = handle_telegram_chat_failure(&ctx, &sub, &failure)
        .await
        .unwrap();
    assert!(handled);
    runtime.drain_commands();

    assert!(crate::state::is_blocked_by_user_pause(
        &runtime.persistent.subscriptions["S_BLK"]
    ));
    assert!(!runtime.persistent.subscriptions["S_BLK"].enabled);
}

#[tokio::test]
async fn regional_and_address_house_change_hints_dispatch_end_to_end() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(999_001);
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let mut sub = make_subscription("S_HINT", 611, "611");
    sub.notify_on_outage_info_changes = true;
    let day_state = DayMessageState {
        day_epoch: today_ep,
        message_id: 70,
        published_group_key: "GPV1.1".into(),
        notification_hash: "old-hash".into(),
        ..DayMessageState::default()
    };
    sub.day_messages.insert(today_ep.to_string(), day_state);
    register_sub(&mut runtime, &sub);

    // Seed Data API binding + subscription + region schedule
    harness.data_api_store.bindings.lock().insert(
        "S_HINT".into(),
        BotDataApiBinding {
            bot_id: 999_001,
            legacy_subscription_id: "S_HINT".into(),
            telegram_user_id: 611,
            user_subscription_id: 88,
            address_id: Some("addr-88".into()),
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: "Хрещатик".into(),
            building: "1".into(),
            last_synchronized_at_utc: now,
            mapping_generation: "g1".into(),
        },
    );

    let personal = DtekDataApiSubscription {
        id: 88,
        user_subscription_id: 88,
        address_id: Some("addr-88".into()),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "Хрещатик".into(),
        building: "1".into(),
        label: "Хрещатик 1".into(),
        enabled: true,
        monitoring_active: true,
        is_stale: false,
        last_checked_at: Some(now.to_rfc3339()),
        data_status: Some(DtekDataApiDataStatus {
            status: "current".into(),
            ..DtekDataApiDataStatus::default()
        }),
        state: Some(json!({
            "address_available": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "Хрещатик",
                "building": "1"
            },
            "groups": ["GPV1.1"],
            "outage": {
                "reported": true,
                "kind": "emergency",
                "reason": "Аварійне відключення",
                "sub_type": "Аварійне відключення",
                "start_text": "11:00",
                "end_text": "15:00"
            }
        })),
        ..DtekDataApiSubscription::default()
    };
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(611, vec![personal]);

    let (_, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[15, 16],
        &[],
        None,
        None,
        "01.06.2026 12:00",
    );
    harness.data_api.regions.lock().insert(
        "dtek-kyiv".into(),
        DtekDataApiRegionSchedule {
            source_id: "dtek-kyiv".into(),
            region: "kyiv".into(),
            affiliation: "м. Київ".into(),
            source_url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
            snapshot_id: 42,
            observed_at: now.to_rfc3339(),
            last_checked_at: Some(now.to_rfc3339()),
            schedule_source: None,
            is_stale: false,
            fact: sched_root["fact"].clone(),
            preset: sched_root["preset"].clone(),
            messages: Value::Null,
        },
    );

    let mut regional = RegionalWatchCoordinator::new();
    let house_coord = HouseOutageCoordinator::new();

    // 1. Pushed regional change hint queues a pending pass (returns false until pass drains)
    let done_before_drain = regional
        .publish_regional_change_hint(&ports, &handle, &cfg, "dtek-kyiv", 42, now)
        .await
        .unwrap();
    assert!(!done_before_drain);
    assert_eq!(regional.pending_pass_count(), 1);

    // 2. Pushed address house-outage change hint sends the emergency alert
    let house_ok = regional
        .publish_address_house_change_hint(
            &house_coord,
            &ports,
            &handle,
            &cfg,
            &AddressHouseChangeHint {
                address_id: "addr-88",
                event_id: 101,
                now_utc: now,
            },
        )
        .await
        .unwrap();
    assert!(house_ok);
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, .. }
        if chat_id == "611" && text.contains("Аварійне відключення")
    )));
}

struct SiblingAlreadySentOpsStore {
    inner: MockOperationalStoresPort,
    sibling_acks: Mutex<usize>,
}

#[async_trait]
impl OperationalStoresPort for SiblingAlreadySentOpsStore {
    async fn enqueue_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
    ) -> BotResult<InteractiveSyncEnqueueOutcome> {
        self.inner.enqueue_interactive_sync(db_path, job).await
    }
    async fn recover_interactive_sync(&self, db_path: &Path) -> BotResult<()> {
        self.inner.recover_interactive_sync(db_path).await
    }
    async fn claim_interactive_sync(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<InteractiveSyncJob>> {
        self.inner.claim_interactive_sync(db_path).await
    }
    async fn finish_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
        retry: bool,
    ) -> BotResult<()> {
        self.inner
            .finish_interactive_sync(db_path, job, retry)
            .await
    }
    async fn observe_and_claim_reminder(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        occurrences: &[ScheduleReminderOccurrence],
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ScheduleReminderClaim>> {
        self.inner
            .observe_and_claim_reminder(
                db_path,
                publication_id,
                target_fingerprint,
                occurrences,
                now_utc,
            )
            .await
    }
    async fn acknowledge_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
    ) -> BotResult<()> {
        self.inner.acknowledge_reminder(db_path, claim).await
    }
    async fn retry_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.inner
            .retry_reminder(db_path, claim, retry_at_utc)
            .await
    }
    async fn observe_and_claim_house_outage(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        observation: Option<&HouseOutageObservation>,
        enabled: bool,
        now_utc: DateTime<Utc>,
        emergency_only: bool,
        notify_restoration_time_changes: bool,
    ) -> BotResult<Option<HouseOutageNotificationClaim>> {
        self.inner
            .observe_and_claim_house_outage(
                db_path,
                publication_id,
                target_fingerprint,
                observation,
                enabled,
                now_utc,
                emergency_only,
                notify_restoration_time_changes,
            )
            .await
    }
    async fn reserve_house_outage_target(
        &self,
        _db_path: &Path,
        _claim: &HouseOutageNotificationClaim,
        now_utc: DateTime<Utc>,
    ) -> BotResult<HouseOutageTargetReservationResult> {
        Ok(HouseOutageTargetReservationResult {
            status: HouseOutageTargetReservation::AlreadySent,
            retry_at: now_utc,
        })
    }
    async fn acknowledge_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        expiry: Option<dtek_storage::house_outage_notifications::NoticeExpiry>,
    ) -> BotResult<()> {
        self.inner
            .acknowledge_house_outage(db_path, claim, expiry)
            .await
    }
    async fn acknowledge_house_outage_sibling(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
    ) -> BotResult<()> {
        *self.sibling_acks.lock() += 1;
        self.inner
            .acknowledge_house_outage_sibling(db_path, claim)
            .await
    }
    async fn retry_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.inner
            .retry_house_outage(db_path, claim, retry_at_utc)
            .await
    }
    async fn save_delivery_metric(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
    ) -> BotResult<()> {
        self.inner.save_delivery_metric(db_path, metric).await
    }
    async fn load_recent_delivery_metrics(
        &self,
        db_path: &Path,
        limit: usize,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>> {
        self.inner
            .load_recent_delivery_metrics(db_path, limit)
            .await
    }
    async fn load_delivery_diagnostics(
        &self,
        db_path: &Path,
        source_key: &str,
        update_id: &str,
    ) -> BotResult<Vec<ScheduleDeliveryRecipientSnapshot>> {
        self.inner
            .load_delivery_diagnostics(db_path, source_key, update_id)
            .await
    }
    async fn has_active_post_appearance_launch(
        &self,
        db_path: &Path,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        self.inner
            .has_active_post_appearance_launch(db_path, now_utc)
            .await
    }
    async fn issue_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
        fingerprint: &str,
        expires_at_utc: DateTime<Utc>,
        message_id: Option<i32>,
    ) -> BotResult<Option<i32>> {
        self.inner
            .issue_post_appearance_launch(
                db_path,
                user_id,
                subscription_id,
                launch_id,
                fingerprint,
                expires_at_utc,
                message_id,
            )
            .await
    }
    async fn read_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
    ) -> BotResult<Option<PostAppearanceLaunchRow>> {
        self.inner
            .read_post_appearance_launch(db_path, user_id, subscription_id)
            .await
    }
    async fn consume_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
    ) -> BotResult<()> {
        self.inner
            .consume_post_appearance_launch(db_path, user_id, subscription_id, launch_id)
            .await
    }
    async fn cancel_owner_post_appearance_launches(
        &self,
        db_path: &Path,
        user_id: i64,
    ) -> BotResult<Vec<i32>> {
        self.inner
            .cancel_owner_post_appearance_launches(db_path, user_id)
            .await
    }
    async fn issue_template_editor_grant(
        &self,
        db_path: &Path,
        owner_user_id: i64,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<String> {
        self.inner
            .issue_template_editor_grant(db_path, owner_user_id, subscription_id, now_utc)
            .await
    }
    async fn find_template_editor_grant_by_hash(
        &self,
        db_path: &Path,
        token_hash: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<TemplateEditorGrantRow>> {
        self.inner
            .find_template_editor_grant_by_hash(db_path, token_hash, now_utc)
            .await
    }
    async fn read_pending_webapp_submissions(
        &self,
        inbox_db_path: &Path,
        now_utc: DateTime<Utc>,
        limit: usize,
    ) -> BotResult<Vec<WebAppSubmissionRow>> {
        self.inner
            .read_pending_webapp_submissions(inbox_db_path, now_utc, limit)
            .await
    }
    async fn complete_webapp_submission(
        &self,
        inbox_db_path: &Path,
        user_id: i64,
        launch_id: &str,
        success: bool,
        message: &str,
        completed_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        self.inner
            .complete_webapp_submission(
                inbox_db_path,
                user_id,
                launch_id,
                success,
                message,
                completed_at_utc,
            )
            .await
    }
    async fn append_resolved_schedule(
        &self,
        audit_db_path: &Path,
        entry: &ResolvedAddressScheduleEntry,
    ) -> BotResult<()> {
        self.inner
            .append_resolved_schedule(audit_db_path, entry)
            .await
    }
    async fn load_recent_resolved_schedules(
        &self,
        audit_db_path: &Path,
        limit: usize,
        subscription_key: Option<&str>,
    ) -> BotResult<Vec<ResolvedAddressScheduleEntry>> {
        self.inner
            .load_recent_resolved_schedules(audit_db_path, limit, subscription_key)
            .await
    }
    async fn load_resolved_subscription_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleSubscriptionStat>> {
        self.inner
            .load_resolved_subscription_stats(audit_db_path)
            .await
    }
    async fn load_resolved_address_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleAddressStat>> {
        self.inner.load_resolved_address_stats(audit_db_path).await
    }
    async fn prune_resolved_schedule_history_batch(
        &self,
        audit_db_path: &Path,
        cutoff_utc: DateTime<Utc>,
        after_entry_id: i64,
        after_payload_hash: Option<&str>,
        batch_size: usize,
    ) -> BotResult<RetentionPruneBatchResult> {
        self.inner
            .prune_resolved_schedule_history_batch(
                audit_db_path,
                cutoff_utc,
                after_entry_id,
                after_payload_hash,
                batch_size,
            )
            .await
    }
    async fn load_community_forum_config(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<crate::ports::CommunityForumConfig>> {
        self.inner.load_community_forum_config(db_path).await
    }
    async fn save_community_forum_config(
        &self,
        db_path: &Path,
        config: &crate::ports::CommunityForumConfig,
    ) -> BotResult<()> {
        self.inner.save_community_forum_config(db_path, config).await
    }
}

#[tokio::test]
async fn house_outage_already_sent_sibling_acknowledges_without_duplicate_telegram_send() {
    let harness = MockBotHarness::new();
    let scripted = Arc::new(SiblingAlreadySentOpsStore {
        inner: MockOperationalStoresPort::default(),
        sibling_acks: Mutex::new(0),
    });
    let mut ports = harness.ports();
    ports.ops_store = Arc::clone(&scripted) as Arc<dyn OperationalStoresPort>;

    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();

    let mut sub = make_subscription("S_SIB", 622, "622");
    sub.notify_on_outage_info_changes = true;
    sub.dtek_outage_emergency_only = false;
    register_sub(&mut runtime, &sub);

    let personal = DtekDataApiSubscription {
        id: 99,
        user_subscription_id: 99,
        address_id: Some("addr-99".into()),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "Хрещатик".into(),
        building: "1".into(),
        enabled: true,
        monitoring_active: true,
        last_checked_at: Some(now.to_rfc3339()),
        data_status: Some(DtekDataApiDataStatus {
            status: "current".into(),
            ..DtekDataApiDataStatus::default()
        }),
        state: Some(json!({
            "address_available": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "Хрещатик",
                "building": "1"
            },
            "outage": {
                "reported": true,
                "kind": "emergency",
                "reason": "Аварійне відключення",
                "sub_type": "Аварійне відключення",
                "start_text": "10:00",
                "end_text": "14:00"
            }
        })),
        ..DtekDataApiSubscription::default()
    };
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(622, vec![personal.clone()]);

    let coord = HouseOutageCoordinator::new();
    let expected_target = interactive_sync_target(&sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let ok =
        process_house_outage_notification(&coord, &ctx, &sub, &personal, &expected_target, None)
            .await
            .unwrap();
    assert!(ok);
    assert_eq!(*scripted.sibling_acks.lock(), 1);
    assert!(harness.telegram.recorded_calls().is_empty());
}

#[tokio::test]
async fn interactive_sync_template_quiet_edits_photos_in_place_and_formats_result_texts() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let mut sub = make_subscription("S_TQ", 755, "755");
    let day_state = DayMessageState {
        day_epoch: today_ep,
        message_id: 321,
        published_group_key: "GPV1.1".into(),
        caption_frame: CAPTION_FRAME_DAY_LABEL.into(),
        ..DayMessageState::default()
    };
    sub.day_messages.insert(today_ep.to_string(), day_state);
    register_sub(&mut runtime, &sub);

    let (sched_json, _) = build_schedule_json(
        today_ep,
        None,
        &[15, 16],
        &[],
        None,
        None,
        "01.06.2026 12:00",
    );
    harness.collector.snapshots.lock().insert(
        "kyiv".into(),
        DtekRegionSnapshot::ok(sched_json, HashMap::new(), None, None),
    );

    let msg = queue_interactive_sync(
        &ports,
        &handle,
        &cfg,
        &InteractiveSyncRequest {
            reply_chat_id: 755,
            owner_user_id: 755,
            subscription_id: Some("S_TQ"),
            initial_publication: false,
            kind: TEMPLATE_EDITOR_QUIET_REFRESH_KIND,
            previous_group_key: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(msg, "Перевірку додано до черги. Повідомлю результат.");

    let ran = run_interactive_sync_tick(&ports, &handle, &cfg, &cooldowns, now)
        .await
        .unwrap();
    assert!(ran);
    runtime.drain_commands();

    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::EditPhotoMedia { message_id, .. } if *message_id == 321
    )));
    // Quiet refresh sends NO status text message back to the owner!
    assert!(!harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, .. } if chat_id == "755"
    )));

    // Verify completion text variants
    let ctx = PublishContext::new(
        &ports,
        &handle,
        &cfg,
        &cooldowns,
        SendLane::Interactive,
        now,
    );
    let make_job = |kind: &str, prev_group: Option<&str>| InteractiveSyncJob {
        id: 1,
        dedup_key: "k".into(),
        owner_user_id: 755,
        reply_chat_id: 755,
        subscription_id: Some("S_TQ".into()),
        target_fingerprint: None,
        initial_publication: kind == "initial",
        kind: kind.into(),
        previous_group_key: prev_group.map(str::to_string),
        attempts: 0,
    };
    let mut sub_g2 = sub.clone();
    sub_g2.group_key = Some("GPV2.1".into());
    assert!(
        build_interactive_sync_result_text(&ctx, &make_job("initial", None), Some(&sub_g2))
            .contains("✅ Налаштування завершено!")
    );
    let mut queue = sub_g2.clone();
    queue.street.clear();
    queue.house.clear();
    queue.manual_group_key = queue.group_key.clone();
    queue.address_label = "м. Київ, Група 2.1".into();
    let text = build_interactive_sync_result_text(&ctx, &make_job("initial", None), Some(&queue));
    assert_eq!(text.matches("Група 2.1").count(), 1);
    assert!(text.contains("м. Київ"));
    assert!(text.contains("Без адреси"));
    assert!(build_interactive_sync_result_text(
        &ctx,
        &make_job(TEMPLATE_EDITOR_SYNC_KIND, None),
        Some(&sub_g2)
    )
    .contains("Новий вигляд поста застосовано"));
    assert!(build_interactive_sync_result_text(
        &ctx,
        &make_job("group_auto", Some("GPV1.1")),
        Some(&sub_g2)
    )
    .contains("Група 1.1 → Група 2.1"));
}

#[tokio::test]
async fn schedule_changes_are_forwarded_to_renderer_for_all_groups_and_personal_updates() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    // 1. All-groups subscription with show_schedule_changes = true
    let mut all_sub = make_subscription("S_ALL_CHG", 901, "-100901");
    all_sub.is_all_groups_subscription = true;
    all_sub.group_key = None;
    all_sub.group_label = None;
    all_sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_schedule_changes: true,
        ..PostAppearanceSettings::default()
    });
    register_sub(&mut runtime, &all_sub);

    let (sched_v1, root_v1) = build_schedule_json(
        today_ep,
        None,
        &[15],
        &[16],
        None,
        None,
        "01.06.2026 12:00",
    );
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let first_all = publish_all_groups_today_and_tomorrow(
        &ctx,
        &mut all_sub,
        &sched_v1,
        &root_v1,
        &[today_ep],
        KYIV_TZ,
    )
    .await
    .unwrap();
    assert!(first_all.success);
    runtime.drain_commands();

    {
        let calls = harness.renderer.calls.lock();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].is_all_groups);
        assert!(calls[0].schedule_changes.is_none());
    }

    // Second publish: GPV1.1 changes outage from hour 15 -> hour 17, GPV2.1 stays at hour 16
    let (sched_v2, root_v2) = build_schedule_json(
        today_ep,
        None,
        &[17],
        &[16],
        None,
        None,
        "01.06.2026 12:15",
    );
    let now2 = now + Duration::minutes(15);
    let ctx2 = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now2);
    let second_all = publish_all_groups_today_and_tomorrow(
        &ctx2,
        &mut all_sub,
        &sched_v2,
        &root_v2,
        &[today_ep],
        KYIV_TZ,
    )
    .await
    .unwrap();
    assert!(second_all.success);
    runtime.drain_commands();

    {
        let calls = harness.renderer.calls.lock();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].is_all_groups);
        let changes = calls[1]
            .schedule_changes
            .as_ref()
            .expect("all-groups update must pass schedule_changes");
        assert!(changes.contains_key("GPV1.1"));
        assert!(!changes.contains_key("GPV2.1"));
        // Hour 15 (1-based index 15 => 14:00-15:00 => halves 28,29) was removed; hour 17 (halves 32,33) added
        assert_eq!(changes["GPV1.1"].changes[28], "removed");
        assert_eq!(changes["GPV1.1"].changes[29], "removed");
        assert_eq!(changes["GPV1.1"].changes[32], "added");
        assert_eq!(changes["GPV1.1"].changes[33], "added");
    }

    // 2. Personal subscription with show_schedule_changes = true
    let mut pers_sub = make_subscription("S_PERS_CHG", 902, "-100902");
    pers_sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_schedule_changes: true,
        ..PostAppearanceSettings::default()
    });
    register_sub(&mut runtime, &pers_sub);

    let first_pers = publish_today_and_tomorrow(
        &ctx,
        &mut pers_sub,
        &sched_v1,
        &root_v1,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(first_pers.success);
    runtime.drain_commands();

    let second_pers = publish_today_and_tomorrow(
        &ctx2,
        &mut pers_sub,
        &sched_v2,
        &root_v2,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(second_pers.success);
    runtime.drain_commands();

    {
        let calls = harness.renderer.calls.lock();
        assert_eq!(calls.len(), 4);
        assert!(!calls[2].is_all_groups);
        assert!(calls[2].schedule_changes.is_none());
        assert!(!calls[3].is_all_groups);
        let changes = calls[3]
            .schedule_changes
            .as_ref()
            .expect("personal update must pass schedule_changes");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes["GPV1.1"].changes[28], "removed");
        assert_eq!(changes["GPV1.1"].changes[29], "removed");
        assert_eq!(changes["GPV1.1"].changes[32], "added");
        assert_eq!(changes["GPV1.1"].changes[33], "added");
    }
}

#[tokio::test]
async fn address_hint_ignores_null_address_id_bindings() {
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(999_001);
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();

    let sub_null = make_subscription("S_NULL_ADDR", 611, "611");
    let sub_other = make_subscription("S_OTHER_ADDR", 612, "612");
    register_sub(&mut runtime, &sub_null);
    register_sub(&mut runtime, &sub_other);

    harness.data_api_store.bindings.lock().insert(
        "S_NULL_ADDR".into(),
        BotDataApiBinding {
            bot_id: 999_001,
            legacy_subscription_id: "S_NULL_ADDR".into(),
            telegram_user_id: 611,
            user_subscription_id: 88,
            address_id: None,
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: "Хрещатик".into(),
            building: "1".into(),
            last_synchronized_at_utc: now,
            mapping_generation: "g1".into(),
        },
    );
    harness.data_api_store.bindings.lock().insert(
        "S_OTHER_ADDR".into(),
        BotDataApiBinding {
            bot_id: 999_001,
            legacy_subscription_id: "S_OTHER_ADDR".into(),
            telegram_user_id: 612,
            user_subscription_id: 89,
            address_id: Some("addr-other".into()),
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: "Хрещатик".into(),
            building: "1".into(),
            last_synchronized_at_utc: now,
            mapping_generation: "g2".into(),
        },
    );

    let mut regional = RegionalWatchCoordinator::new();
    let house_coord = HouseOutageCoordinator::new();
    let ok = regional
        .publish_address_house_change_hint(
            &house_coord,
            &ports,
            &handle,
            &cfg,
            &AddressHouseChangeHint {
                address_id: "addr-target",
                event_id: 500,
                now_utc: now,
            },
        )
        .await
        .unwrap();
    assert!(ok);
    assert!(
        harness.telegram.recorded_calls().is_empty(),
        "NULL or unrelated address_id bindings must not receive unrelated address hints"
    );
}

#[tokio::test]
async fn source_sync_rate_limited_does_not_raise_source_unavailable_alert() {
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    cfg.bot
        .region_sources
        .insert("lviv".into(), "https://poweron.loe.lviv.ua/".into());
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(999_001);
    let harness = MockBotHarness::new();
    *harness.data_api.region_error.lock() = Some(crate::test_doubles::MockDataApiError {
        classification: "rate_limited".into(),
        status_code: Some(429),
        retry_after_secs: Some(60),
        message: "DTEK data API request failed (rate_limited).".into(),
    });
    let ports = harness.ports();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();

    let mut sub = make_subscription("S_LVIV_RL", 701, "-100701");
    sub.region_id = "lviv".into();
    sub.manual_group_key = Some("GPV6.2".into());
    register_sub(&mut runtime, &sub);

    let cooldowns = ChatCooldownTracker::new();
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let report = sync_subscription_batch(
        &ctx,
        &[sub],
        &handle.enabled_subscriptions_snapshot(),
        false,
        true,
    )
    .await
    .unwrap();
    assert!(!report.completed);
    assert_eq!(report.failed, 1);

    runtime.drain_commands();
    let sent_alerts = flush_source_sync_alerts(&ctx).await.unwrap();
    assert_eq!(
        sent_alerts, 0,
        "429 rate_limited must not trigger admin source-unavailable alert"
    );
    assert!(
        !runtime.persistent.source_sync_regions.contains_key("lviv"),
        "lviv must not be marked unavailable on Data API 429"
    );
    assert!(
        runtime.persistent.subscriptions["S_LVIV_RL"]
            .last_sync_error
            .is_none(),
        "last_sync_error must remain clean on transient Data API 429"
    );
}

struct DelayedRenderer {
    inner: Arc<crate::test_doubles::MockDayRendererPort>,
    delay: std::time::Duration,
}

#[async_trait]
impl crate::ports::DayRendererPort for DelayedRenderer {
    async fn warm_up(
        &self,
        options: &dtek_core::config::TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<()> {
        self.inner.warm_up(options, base_data_dir).await
    }

    async fn render_personal(
        &self,
        schedule_json: &str,
        group_key: &str,
        day_epoch: i64,
        address_label: &str,
        subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<
            &std::collections::BTreeMap<String, dtek_core::schedule::ScheduleDayChanges>,
        >,
        options: &dtek_core::config::TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<Vec<u8>> {
        tokio::time::sleep(self.delay).await;
        self.inner
            .render_personal(
                schedule_json,
                group_key,
                day_epoch,
                address_label,
                subscription,
                schedule_changes,
                options,
                base_data_dir,
            )
            .await
    }

    async fn render_all_groups(
        &self,
        schedule_json: &str,
        day_epoch: i64,
        subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<
            &std::collections::BTreeMap<String, dtek_core::schedule::ScheduleDayChanges>,
        >,
        options: &dtek_core::config::TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<Vec<u8>> {
        tokio::time::sleep(self.delay).await;
        self.inner
            .render_all_groups(
                schedule_json,
                day_epoch,
                subscription,
                schedule_changes,
                options,
                base_data_dir,
            )
            .await
    }

    fn validate_custom_html(&self, html: &str) -> Result<String, String> {
        self.inner.validate_custom_html(html)
    }

    fn image_template_identity(&self, subscription: &ChannelSubscriptionState) -> String {
        self.inner.image_template_identity(subscription)
    }
}

#[tokio::test]
async fn concurrent_scheduled_sync_and_regional_watch_publish_once_without_duplicates() {
    let cfg = sample_config();
    let (mut runtime, handle) = BotRuntimeState::new();
    let harness = MockBotHarness::new();
    let mut ports = harness.ports();
    ports.renderer = Arc::new(DelayedRenderer {
        inner: Arc::clone(&harness.renderer),
        delay: std::time::Duration::from_millis(60),
    });

    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    let (sched_v1, root_v1) = build_schedule_json(
        today_ep,
        None,
        &[17, 18, 19],
        &[],
        None,
        None,
        "01.06.2026 05:54",
    );
    let (sched_v2, _root_v2) = build_schedule_json(
        today_ep,
        None,
        &[16, 17, 18, 19],
        &[],
        None,
        None,
        "01.06.2026 10:07",
    );

    // Seed subscription with delete_old_message_on_schedule_update=true and an initial published day (v1)
    let mut sub = make_subscription("S_RACE_1", 950, "-318590452");
    sub.manual_group_key = Some("GPV1.1".into());
    sub.group_key = Some("GPV1.1".into());
    sub.delete_old_message_on_schedule_update = true;
    sub.notify_on_schedule_changes = true;
    register_sub(&mut runtime, &sub);

    let cooldowns = ChatCooldownTracker::new();
    let init_ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let init_res = publish_today_and_tomorrow(
        &init_ctx,
        &mut sub,
        &sched_v1,
        &root_v1,
        &[today_ep],
        KYIV_TZ,
        PublishDayOptions {
            current_group_key: Some("GPV1.1"),
            ..PublishDayOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(init_res.success);
    runtime.drain_commands();

    let old_message_id = runtime.persistent.subscriptions["S_RACE_1"].day_messages
        [&today_ep.to_string()]
        .message_id;
    assert!(old_message_id > 0);
    let initial_telegram_calls = harness.telegram.recorded_calls().len();

    // Prepare v2 schedule in collector (for both ScheduledSync and RegionalWatchCoordinator)
    let snap_v2 = DtekRegionSnapshot::ok(sched_v2.clone(), HashMap::new(), None, None);
    harness
        .collector
        .snapshots
        .lock()
        .insert("kyiv".into(), snap_v2.clone());

    // Queue v2 regional pass in RegionalWatchCoordinator (mimicking RegionalScheduleWatch)
    let t_update = now + Duration::minutes(10);
    let mut regional = RegionalWatchCoordinator::new();
    regional.refresh_probe_keys(&handle, &cfg, now);
    regional.record_regular_confirmation(ConfirmedRegularPublication {
        subscription_id: "S_RACE_1".into(),
        target: interactive_sync_target(&sub),
        owner_revision: 0,
        group_key: "GPV1.1".into(),
        use_api: false,
        data_obtained_at_utc: now,
        source_updated_at: None,
    });
    // Prime with v1 first so v2 triggers a pending regional pass
    let snap_v1 = DtekRegionSnapshot::ok(sched_v1, HashMap::new(), None, None);
    let key = RegionalWatchCoordinator::regional_key("kyiv", false);
    let _ = regional
        .observe_regional_probe_result(
            &ports,
            &handle,
            &cfg,
            &RegionalProbeObservation {
                key: &key,
                snapshot: &snap_v1,
                now_utc: now,
                reconcile_hint: false,
            },
        )
        .await
        .unwrap();
    let _ = regional
        .observe_regional_probe_result(
            &ports,
            &handle,
            &cfg,
            &RegionalProbeObservation {
                key: &key,
                snapshot: &snap_v2,
                now_utc: t_update,
                reconcile_hint: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(regional.pending_pass_count(), 1);

    // Run ScheduledSync (sync_subscription_batch) AND RegionalScheduleWatch CONCURRENTLY
    // without draining StateHandle commands in between!
    let stale_batch = vec![runtime.persistent.subscriptions["S_RACE_1"].clone()];
    let enabled_snapshot = handle.enabled_subscriptions_snapshot();
    let sync_ctx =
        PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, t_update);

    let (sync_res, regional_res) = tokio::join!(
        sync_subscription_batch(&sync_ctx, &stale_batch, &enabled_snapshot, false, false),
        regional.run_regional_publication_slice(&ports, &handle, &cfg, t_update),
    );
    sync_res.unwrap();
    regional_res.unwrap();

    // Verify Telegram calls made during the concurrent v2 update
    let new_calls = &harness.telegram.recorded_calls()[initial_telegram_calls..];
    let photo_sends = new_calls
        .iter()
        .filter(|c| {
            matches!(c, RecordedTelegramCall::SendPhoto { chat_id, .. } if chat_id == "-318590452")
        })
        .count();
    let old_deletes = new_calls
        .iter()
        .filter(|c| {
            matches!(
                c,
                RecordedTelegramCall::DeleteMessage { chat_id, message_id }
                if chat_id == "-318590452" && *message_id == old_message_id
            )
        })
        .count();

    assert_eq!(
        photo_sends, 1,
        "Concurrent ScheduledSync + RegionalWatch must send photo exactly once (got {photo_sends})"
    );
    assert_eq!(
        old_deletes, 1,
        "Old message must be deleted exactly once (got {old_deletes})"
    );

    runtime.drain_commands();
    let history = &runtime.persistent.subscriptions["S_RACE_1"].change_history;
    assert_eq!(
        history.len(),
        1,
        "Concurrent publish must append exactly 1 change_history entry (got {})",
        history.len()
    );
}

#[tokio::test]
async fn source_sync_batch_failures_preserve_all_subscription_ids() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();

    let sub1 = make_subscription("S_FAIL_1", 801, "801");
    let sub2 = make_subscription("S_FAIL_2", 802, "802");
    let sub3 = make_subscription("S_FAIL_3", 803, "803");
    register_sub(&mut runtime, &sub1);
    register_sub(&mut runtime, &sub2);
    register_sub(&mut runtime, &sub3);

    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    // Record three failures in a row BEFORE draining commands: atomic MutateSourceSyncRegion
    // must keep every failing subscription ID instead of clobbering with a stale snapshot.
    record_subscription_source_failure(&ctx, "kyiv", &sub1.subscription_id, "timeout 1");
    record_subscription_source_failure(&ctx, "kyiv", &sub2.subscription_id, "timeout 2");
    record_subscription_source_failure(&ctx, "kyiv", &sub3.subscription_id, "timeout 3");

    runtime.drain_commands();
    let region_state = runtime
        .persistent
        .source_sync_regions
        .get("kyiv")
        .expect("kyiv source_sync_regions entry");
    assert_eq!(region_state.failing_subscription_ids.len(), 3);
    assert!(region_state.failing_subscription_ids.contains("S_FAIL_1"));
    assert!(region_state.failing_subscription_ids.contains("S_FAIL_2"));
    assert!(region_state.failing_subscription_ids.contains("S_FAIL_3"));
}

#[test]
fn obsolete_group_requires_complete_rows_today_and_absence_on_every_day() {
    use super::source_sync::is_group_obsolete_in_fact_and_preset;
    let today = 1_780_261_200;
    let rows: serde_json::Map<_, _> = (1..=12)
        .map(|n| (format!("GPV{n}.1"), build_day_hours(&[])))
        .collect();
    let preset = json!({"time_zone": build_24h_time_zone()});
    let obsolete =
        |fact: &Value| is_group_obsolete_in_fact_and_preset(fact, Some(&preset), "GPV1.2", today);
    let mut fact = json!({"data": {(today - 86400).to_string(): rows}});
    assert!(!obsolete(&fact));
    fact["data"][today.to_string()] = json!(rows);
    assert!(obsolete(&fact));
    let mut tomorrow = fact.clone();
    tomorrow["data"][(today + 86400).to_string()] = json!({"GPV1.2": {"1": "yes"}});
    assert!(!obsolete(&tomorrow));
    fact["data"][today.to_string()]["GPV1.1"]["24"] = json!("unknown");
    assert!(!obsolete(&fact));
    fact["data"][today.to_string()]["GPV1.1"] = json!({"1": "yes"});
    assert!(!obsolete(&fact));
}

#[test]
fn obsolete_group_command_cannot_clear_a_newer_manual_choice() {
    let (mut runtime, handle) = BotRuntimeState::new();
    let mut sub = make_subscription("manual", 42, "42");
    sub.manual_group_key = Some("GPV1.2".into());
    let expected_target = interactive_sync_target(&sub);
    register_sub(&mut runtime, &sub);
    let now = Utc::now();
    assert!(!handle.obsolete_groups.confirm("manual", &expected_target, now));
    sub.manual_group_key = Some("GPV2.1".into());
    register_sub(&mut runtime, &sub);
    assert!(!handle.obsolete_groups.confirm("manual", &expected_target, now + Duration::minutes(1)));
    handle
        .post(crate::state::StateCommand::ClearObsoleteManualGroup {
            subscription_id: sub.subscription_id.clone(),
            expected_target: expected_target.clone(),
            updated_at_utc: Utc::now(),
        })
        .unwrap();
    handle
        .post(crate::state::StateCommand::MarkObsoleteGroup {
            subscription_id: sub.subscription_id.clone(),
            expected_target,
            marker: "obsolete-group: old".into(),
            updated_at_utc: Utc::now(),
        })
        .unwrap();
    runtime.drain_commands();
    assert!(runtime.persistent.subscriptions["manual"].last_sync_error.is_none());
    assert_eq!(
        runtime.persistent.subscriptions["manual"].manual_group_key,
        sub.manual_group_key
    );
}

#[tokio::test]
async fn obsolete_group_readiness_restarts_confirmation_after_incomplete_data() {
    use crate::data_api::{run_readiness_loop_tick, DataApiRoutingState, ReadinessLoopState};
    use dtek_core::models::{BotDataApiBootstrapCheckpoint, BotDataApiBootstrapPhase};
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    cfg.data_api.automatic_bootstrap = true;
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let today = local_day_epoch(now.date_naive(), KYIV_TZ).to_string();
    let mut sub = make_subscription("manual", 901, "901");
    sub.manual_group_key = Some("GPV1.2".into());
    register_sub(&mut runtime, &sub);
    let mut routing = DataApiRoutingState {
        bot_id: 999001,
        checkpoint: Some(BotDataApiBootstrapCheckpoint {
            api_base_url: cfg.data_api.base_url.clone(),
            bot_id: 999001,
            phase: BotDataApiBootstrapPhase::Registered,
            ..Default::default()
        }),
        ..Default::default()
    };
    routing.saved_bindings.insert(
        sub.subscription_id.clone(),
        BotDataApiBinding {
            bot_id: routing.bot_id,
            legacy_subscription_id: sub.subscription_id.clone(),
            telegram_user_id: sub.owner_user_id,
            user_subscription_id: 42,
            ..Default::default()
        },
    );
    harness.data_api.subscriptions.lock().insert(
        sub.owner_user_id,
        vec![DtekDataApiSubscription {
            id: 42,
            source_id: "dtek-kyiv".into(),
            street: sub.street.clone(),
            building: sub.house.clone(),
            enabled: true,
            monitoring_active: true,
            ..Default::default()
        }],
    );
    let rows: serde_json::Map<_, _> = (1..=12)
        .map(|n| (format!("GPV{n}.1"), build_day_hours(&[])))
        .collect();
    let mut readiness = ReadinessLoopState::default();
    for sec in [0, 60, 120, 180] {
        let mut region = DtekDataApiRegionSchedule {
            source_id: "dtek-kyiv".into(),
            fact: json!({"data": {(today.clone()): rows}}),
            preset: json!({"time_zone": build_24h_time_zone()}),
            ..Default::default()
        };
        if sec == 60 {
            region.fact["data"][&today]["GPV1.1"]["24"] = json!("unknown");
        }
        harness.data_api.regions.lock().insert(region.source_id.clone(), region);
        run_readiness_loop_tick(
            Path::new("state.db"),
            &cfg,
            &mut routing,
            &mut readiness,
            &ports,
            &handle,
            now + Duration::seconds(sec),
        )
        .await
        .unwrap();
        runtime.drain_commands();
        assert_eq!(
            runtime.persistent.subscriptions["manual"].manual_group_key.is_none(),
            sec == 180,
            "seconds = {sec}"
        );
        assert_eq!(harness.telegram.recorded_calls().len(), usize::from(sec == 180));
    }
}

#[tokio::test]
async fn obsolete_manual_group_migrates_address_sub_and_notifies_group_only_once() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);

    // Build a populated 18-group DTEK Dnipro schedule (GPV1.1..GPV18.1, NO *.2 groups),
    // INCLUDING legacy `preset.sch_names` and `preset.data` still listing retired `*.2` groups
    // just like real DTEK Dnipro / DTEK Kyiv payloads.
    let mut day_groups = serde_json::Map::new();
    let mut preset_sch_names = serde_json::Map::new();
    let mut hours = serde_json::Map::new();
    for h in 1..=24 {
        hours.insert(h.to_string(), serde_json::Value::String("yes".into()));
    }
    for i in 1..=18 {
        day_groups.insert(format!("GPV{i}.1"), serde_json::Value::Object(hours.clone()));
        preset_sch_names.insert(format!("GPV{i}.1"), serde_json::Value::String(format!("Група {i}.1")));
        preset_sch_names.insert(format!("GPV{i}.2"), serde_json::Value::String(format!("Група {i}.2")));
    }
    preset_sch_names.insert("GPV1001.1".into(), serde_json::Value::String("Група 1001.1".into()));
    let mut data_map = serde_json::Map::new();
    data_map.insert(today_ep.to_string(), serde_json::Value::Object(day_groups));
    let sched_root = serde_json::json!({
        "fact": {
            "today": today_ep,
            "update": "01.06.2026 12:00",
            "data": data_map,
        },
        "preset": {
            "sch_names": preset_sch_names,
        }
    });

    // Must detect obsolete `GPV3.2` even though `preset.sch_names` still retains legacy `*.2` labels.
    assert!(
        crate::publication::source_sync::is_group_obsolete_in_fact_and_preset(
            &sched_root["fact"],
            Some(&sched_root["preset"]),
            "GPV3.2",
            today_ep,
        )
    );
    assert!(
        !crate::publication::source_sync::is_group_obsolete_in_fact_and_preset(
            &sched_root["fact"],
            Some(&sched_root["preset"]),
            "GPV18.1",
            today_ep,
        )
    );
    // Group picker must prefer live `fact.data` groups (18) over stale `preset.sch_names` (37),
    // while falling back to `preset` when `fact.data` is empty (e.g., Donetsk).
    let live_picker_groups = dtek_core::schedule::active_group_keys(
        "dtek-dnipro",
        &sched_root["fact"],
        &sched_root["preset"],
    );
    assert_eq!(live_picker_groups.len(), 18);
    assert!(!live_picker_groups.iter().any(|g| g.ends_with(".2")));
    assert!(!live_picker_groups.iter().any(|g| g.starts_with("GPV1001")));
    let empty_fact_fallback = serde_json::json!({
        "fact": { "data": {} },
        "preset": { "sch_names": { "GPV1.1": "1.1", "GPV1.2": "1.2" } }
    });
    assert_eq!(
        dtek_core::schedule::active_group_keys(
            "dtek-donetsk",
            &empty_fact_fallback["fact"],
            &empty_fact_fallback["preset"]
        ),
        vec!["GPV1.1".to_string(), "GPV1.2".to_string()]
    );

    // Partial schedule (< 12 groups, e.g., Ivano-Frankivsk omitting queue 1 temporarily) must NEVER
    // trigger obsolete-group detection.
    let mut partial_day = serde_json::Map::new();
    for q in 2..=6 {
        partial_day.insert(format!("GPV{q}.1"), serde_json::Value::Object(hours.clone()));
        partial_day.insert(format!("GPV{q}.2"), serde_json::Value::Object(hours.clone()));
    }
    let partial_fact = serde_json::json!({
        "data": { today_ep.to_string(): partial_day }
    });
    assert!(
        !crate::publication::source_sync::is_group_obsolete_in_fact_and_preset(
            &partial_fact,
            None,
            "GPV1.1",
            today_ep,
        )
    );

    // Address subscription with obsolete manual group GPV1.2 -> auto-migrated to auto lookup.
    let mut addr_sub = make_subscription("S_OBS_ADDR", 901, "901");
    addr_sub.region_id = "dnipro".into();
    addr_sub.city = "м. Дніпро".into();
    addr_sub.street = "вул. Робоча".into();
    addr_sub.house = "10".into();
    addr_sub.manual_group_key = Some("GPV1.2".into());
    addr_sub.group_key = Some("GPV1.2".into());

    // Group-only subscription with obsolete GPV3.2 -> notifies owner ONCE with inline button.
    let mut grp_sub = make_subscription("S_OBS_GRP", 902, "902");
    grp_sub.region_id = "dnipro".into();
    grp_sub.city.clear();
    grp_sub.street.clear();
    grp_sub.house.clear();
    grp_sub.address_label = "Дніпропетровська обл., Група 3.2".into();
    grp_sub.manual_group_key = Some("GPV3.2".into());
    grp_sub.group_key = Some("GPV3.2".into());
    grp_sub.last_sync_error = Some(
        "source-unavailable: Schedule data is unavailable for day(s) 1796767200.".into(),
    );

    register_sub(&mut runtime, &addr_sub);
    register_sub(&mut runtime, &grp_sub);
    // Seed `dnipro` as already stuck in `is_unavailable` (exact production condition).
    runtime.persistent.source_sync_regions.insert(
        "dnipro".into(),
        dtek_core::models::SourceSyncRegionState {
            is_unavailable: true,
            failing_subscription_ids: ["S_OBS_GRP".to_string()].into_iter().collect(),
            last_error: Some("Schedule data is unavailable for day(s) 1796767200.".into()),
            ..dtek_core::models::SourceSyncRegionState::default()
        },
    );
    // Seed a ghost region with 0 subscriptions ("rivne") to test reconcile_source_sync_regions.
    runtime.persistent.source_sync_regions.insert(
        "rivne".into(),
        dtek_core::models::SourceSyncRegionState {
            is_unavailable: true,
            failing_subscription_ids: ["S_DELETED".to_string()].into_iter().collect(),
            ..dtek_core::models::SourceSyncRegionState::default()
        },
    );
    assert!(runtime.reconcile_source_sync_regions());
    assert!(!runtime.persistent.source_sync_regions.contains_key("rivne"));

    harness.collector.snapshots.lock().insert(
        "dnipro".into(),
        DtekRegionSnapshot::ok(sched_root.to_string(), HashMap::new(), None, None),
    );

    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let enabled = handle.enabled_subscriptions_snapshot();
    let batch = vec![addr_sub.clone(), grp_sub.clone()];
    for sec in [0, 59] {
        let early = ctx.with_now_utc(now + Duration::seconds(sec));
        sync_subscription_batch(&early, &batch, &enabled, false, false)
            .await
            .unwrap();
        runtime.drain_commands();
        assert_eq!(
            runtime.persistent.subscriptions["S_OBS_ADDR"].manual_group_key,
            addr_sub.manual_group_key
        );
        assert_eq!(
            runtime.persistent.subscriptions["S_OBS_GRP"].last_sync_error,
            grp_sub.last_sync_error
        );
        assert!(!harness.telegram.recorded_calls().iter().any(|call| match call {
            RecordedTelegramCall::SendInlineKeyboard { chat_id, .. } => *chat_id == 902,
            RecordedTelegramCall::SendText { chat_id, .. } => chat_id == "901",
            _ => false,
        }));
    }
    let ctx = ctx.with_now_utc(now + Duration::minutes(1));
    sync_subscription_batch(&ctx, &batch, &enabled, false, false)
        .await
        .unwrap();
    runtime.drain_commands();

    // 1) Address sub had manual_group_key cleared automatically and owner 901 notified.
    let updated_addr = &runtime.persistent.subscriptions["S_OBS_ADDR"];
    assert_eq!(updated_addr.manual_group_key, None);
    assert_eq!(updated_addr.last_sync_error, None);
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendText { chat_id, text, .. }
            if chat_id == "901" && text.contains("автовизначення черги")
    )));

    // 2) Group-only sub received inline keyboard notice once & marked with obsolete-group error.
    let updated_grp = &runtime.persistent.subscriptions["S_OBS_GRP"];
    assert!(updated_grp
        .last_sync_error
        .as_deref()
        .is_some_and(|e| e.starts_with(crate::outage_text::OBSOLETE_GROUP_ERROR_PREFIX)));
    assert!(harness.telegram.recorded_calls().iter().any(|c| matches!(
        c,
        RecordedTelegramCall::SendInlineKeyboard { chat_id, text, rows, .. }
            if *chat_id == 902
                && text.contains("більше не існує")
                && !text.contains("/setgroup")
                && rows.iter().flatten().count() == 1
                && rows.iter().flatten().any(|b| matches!(b, crate::ports::InlineButton::Callback { text, data }
                    if text == "🔢 Обрати нову групу"
                        && data == &format!("manage:group_change:{}", crate::parsing::build_manage_target_payload("S_OBS_GRP", 0))))
    )));

    // 3) dnipro must recover from `is_unavailable = true` back to `false` with empty failing set.
    let dnipro_region = runtime
        .persistent
        .source_sync_regions
        .get("dnipro")
        .expect("dnipro region state present");
    assert!(!dnipro_region.is_unavailable);
    assert!(dnipro_region.failing_subscription_ids.is_empty());

    // Another complete pair of observations must not repeat the warning.
    harness.telegram.calls.lock().clear();
    let grp_again = vec![runtime.persistent.subscriptions["S_OBS_GRP"].clone()];
    let enabled2 = handle.enabled_subscriptions_snapshot();
    for minute in [2, 3] {
        let later = ctx.with_now_utc(now + Duration::minutes(minute));
        sync_subscription_batch(&later, &grp_again, &enabled2, false, false)
            .await
            .unwrap();
        runtime.drain_commands();
    }
    assert!(
        !harness.telegram.recorded_calls().iter().any(|c| match c {
            RecordedTelegramCall::SendInlineKeyboard { chat_id, .. } => *chat_id == 902,
            RecordedTelegramCall::SendText { chat_id, .. } => chat_id == "902",
            _ => false,
        }),
        "second sync tick must not re-notify owner 902 for already-notified obsolete group"
    );
}

#[tokio::test]
async fn reminder_loop_cache_skips_idle_polls_and_refreshes_on_epoch_and_due_window() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(999_001);
    let cooldowns = ChatCooldownTracker::new();

    // Outage starts at 14:00 Kyiv = 11:00 UTC on 2026-06-01 (hour slot 15 in 1-based Kyiv schedule).
    // With reminder_minutes = 15, due_at_utc = 10:45:00 UTC.
    let t_early = Utc.with_ymd_and_hms(2026, 6, 1, 7, 0, 0).unwrap();
    let today_ep = local_day_epoch(t_early.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    let (_, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[15, 16],
        &[],
        None,
        None,
        "01.06.2026 09:00",
    );
    harness.data_api.regions.lock().insert(
        "dtek-kyiv".into(),
        DtekDataApiRegionSchedule {
            source_id: "dtek-kyiv".into(),
            region: "kyiv".into(),
            affiliation: "м. Київ".into(),
            source_url: "https://www.dtek-kem.com.ua/ua/shutdowns".into(),
            snapshot_id: 100,
            observed_at: t_early.to_rfc3339(),
            last_checked_at: Some(t_early.to_rfc3339()),
            schedule_source: None,
            is_stale: false,
            fact: sched_root["fact"].clone(),
            preset: sched_root["preset"].clone(),
            messages: Value::Null,
        },
    );

    let mut sub = make_subscription("S_REM_CACHE", 701, "701");
    sub.manual_group_key = Some("GPV1.1".into());
    sub.group_key = Some("GPV1.1".into());
    sub.reminder_minutes = 15;
    sub.reminder_configured_at_utc = Some(t_early - Duration::hours(1));
    register_sub(&mut runtime, &sub);

    let mut cache = ReminderLoopCache::default();

    // 1. Cold tick: observes & caches occurrence, does not send yet.
    let out1 = run_schedule_reminder_tick_with_cache(
        &ports, &handle, &cfg, &cooldowns, &mut cache, t_early,
    )
    .await
    .unwrap();
    assert_eq!(out1.checked, 1);
    assert_eq!(out1.sent, 0);
    assert_eq!(cache.len(), 1);
    let calls_after_1 = harness.data_api.get_region_calls.lock().len();
    assert_eq!(calls_after_1, 1);

    // 2. Idle tick 15s later (outage still ~3h45m away): MUST hit cache with ZERO Data API calls!
    let out2 = run_schedule_reminder_tick_with_cache(
        &ports,
        &handle,
        &cfg,
        &cooldowns,
        &mut cache,
        t_early + Duration::seconds(15),
    )
    .await
    .unwrap();
    assert_eq!(out2.sent, 0);
    assert_eq!(
        harness.data_api.get_region_calls.lock().len(),
        calls_after_1,
        "idle reminder tick far from due window must not hit Data API"
    );

    // 2b. Unrelated region/address bumps MUST NOT invalidate dtek-kyiv's reminder cache!
    handle.bump_region_change_epoch("dtek-dnipro");
    handle.bump_address_change_epoch("addr-unrelated");
    let _ = run_schedule_reminder_tick_with_cache(
        &ports,
        &handle,
        &cfg,
        &cooldowns,
        &mut cache,
        t_early + Duration::seconds(20),
    )
    .await
    .unwrap();
    assert_eq!(
        harness.data_api.get_region_calls.lock().len(),
        calls_after_1,
        "unrelated region/address change events must not invalidate other reminder caches"
    );

    // 3. ChangeFeed bumps dtek-kyiv region epoch: next tick MUST re-fetch immediately!
    handle.bump_region_change_epoch("dtek-kyiv");
    let _ = run_schedule_reminder_tick_with_cache(
        &ports,
        &handle,
        &cfg,
        &cooldowns,
        &mut cache,
        t_early + Duration::seconds(30),
    )
    .await
    .unwrap();
    let calls_after_epoch = harness.data_api.get_region_calls.lock().len();
    assert_eq!(
        calls_after_epoch,
        calls_after_1 + 1,
        "bumping matching region epoch must immediately trigger a fresh reminder fetch"
    );

    // 4. At due_at_utc (10:45:05 UTC) without any epoch bump: MUST bypass cache, fetch fresh
    // region schedule, and deliver the reminder on time!
    let t_due = Utc.with_ymd_and_hms(2026, 6, 1, 10, 45, 5).unwrap();
    if let Some(region) = harness.data_api.regions.lock().get_mut("dtek-kyiv") {
        region.last_checked_at = Some(t_due.to_rfc3339());
    }
    let out_due = run_schedule_reminder_tick_with_cache(
        &ports, &handle, &cfg, &cooldowns, &mut cache, t_due,
    )
    .await
    .unwrap();
    assert_eq!(
        harness.data_api.get_region_calls.lock().len(),
        calls_after_epoch + 1,
        "approaching due window must bypass cache and fetch live schedule"
    );
    assert_eq!(out_due.sent, 1, "due reminder must be delivered on time");
}

#[test]
fn reconcile_drops_false_building_alerts_but_keeps_real_source_failures() {
    let pending = DtekAddressLookupResult::PENDING_ADDRESS_DETAILS;
    for genuine in [false, true] {
        let (mut runtime, _) = BotRuntimeState::new();
        let mut region = dtek_core::models::SourceSyncRegionState {
            is_unavailable: true,
            last_error: Some(pending.into()),
            pending_alerts: vec![dtek_core::models::SourceSyncAlertState {
                error: pending.into(),
                message: Some("stale warning".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        for (id, error) in [("house", pending), ("provider", "timeout")] {
            if id == "provider" && !genuine {
                continue;
            }
            let mut sub = make_subscription(id, 901, "901");
            sub.region_id = "kyiv".into();
            sub.last_sync_error = Some(format!("source-unavailable: {error}"));
            register_sub(&mut runtime, &sub);
            region.failing_subscription_ids.insert(id.into());
        }
        runtime
            .persistent
            .source_sync_regions
            .insert("kyiv".into(), region);
        assert!(runtime.reconcile_source_sync_regions());
        assert!(!runtime.reconcile_source_sync_regions());
        assert!(runtime.persistent.subscriptions["house"]
            .last_sync_error
            .is_none());
        let region = &runtime.persistent.source_sync_regions["kyiv"];
        assert_eq!(region.is_unavailable, genuine);
        assert_eq!(region.pending_alerts.len(), usize::from(genuine));
        if genuine {
            assert_eq!(region.pending_alerts[0].error, "timeout");
            assert!(region.pending_alerts[0].message.is_none());
            assert_eq!(region.pending_alerts[0].subscription_count, 1);
        }
    }
}

#[tokio::test]
async fn retained_subscription_recovers_region_source_outage_without_notifying_owner() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    cfg.bot.region_sources.insert(
        "odesa".into(),
        "https://www.dtek-oem.com.ua/ua/shutdowns".into(),
    );
    let (mut runtime, handle) = BotRuntimeState::new();
    let cooldowns = ChatCooldownTracker::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let today_ep = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    let (_, sched_root) = build_schedule_json(
        today_ep,
        None,
        &[10, 11],
        &[],
        None,
        None,
        "01.06.2026 09:00",
    );

    let mut sub = make_subscription("S_RET_1", 901, "901");
    sub.region_id = "odesa".into();
    sub.group_key = Some("GPV1.1".into());
    sub.manual_group_key = None;
    sub.last_sync_error = Some(format!(
        "{}Збережений графік регіону застарів; очікуємо оновлення.",
        crate::outage_text::SOURCE_SYNC_ERROR_PREFIX
    ));
    register_sub(&mut runtime, &sub);
    runtime.persistent.source_sync_regions.insert(
        "odesa".into(),
        dtek_core::models::SourceSyncRegionState {
            is_unavailable: true,
            unavailable_since_utc: Some(now - Duration::hours(2)),
            last_error: Some("Збережений графік регіону застарів; очікуємо оновлення.".into()),
            failing_subscription_ids: ["S_RET_1".to_string()].into_iter().collect(),
            affected_subscription_ids: ["S_RET_1".to_string()].into_iter().collect(),
            ..dtek_core::models::SourceSyncRegionState::default()
        },
    );
    runtime.publish_snapshot();

    let mut lookups = HashMap::new();
    lookups.insert(
        "S_RET_1".to_string(),
        DtekAddressLookupResult {
            success: true,
            group_key: Some("GPV1.1".into()),
            disposition: dtek_core::models::DtekAddressLookupDisposition::Retained,
            ..DtekAddressLookupResult::default()
        },
    );
    harness.collector.snapshots.lock().insert(
        "odesa".into(),
        DtekRegionSnapshot::ok(sched_root.to_string(), lookups, None, None),
    );

    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let enabled = handle.enabled_subscriptions_snapshot();
    sync_subscription_batch(&ctx, &[sub], &enabled, false, false)
        .await
        .unwrap();
    runtime.drain_commands();

    let region = &runtime.persistent.source_sync_regions["odesa"];
    assert!(
        !region.is_unavailable,
        "retained subscription publishing a fresh regional schedule must recover source_sync_regions"
    );
    assert!(region.failing_subscription_ids.is_empty());
    assert!(
        region.pending_alerts.iter().any(|a| a.is_recovery),
        "region recovery alert should be queued for admins"
    );
    let updated = &runtime.persistent.subscriptions["S_RET_1"];
    assert_eq!(updated.last_sync_error, None);
    assert!(
        !harness.telegram.recorded_calls().iter().any(|c| matches!(
            c,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == "901" && text.contains("Синхронізацію відновлено")
        )),
        "retained subscription must not send owner sync-recovery spam"
    );
}

#[tokio::test]
async fn permission_loss_pauses_one_target_once_and_preserves_owner_access() {
    use crate::state::{telegram_publication_pause_reason, TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR};
    let denied = "Bad Request: need administrator rights in the channel chat";
    assert_eq!(
        telegram_publication_pause_reason(Some(400), Some(denied)),
        Some(TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR)
    );
    for (code, reason) in [
        (429, denied),
        (403, "Forbidden: bot was blocked by the user"),
        (400, "Bad Request: message can't be edited"),
        (400, "connection reset"),
    ] {
        assert_eq!(
            telegram_publication_pause_reason(Some(code), Some(reason)),
            None
        );
    }
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let mut first = make_subscription("denied", 801, "-100800");
    first.last_sync_error = Some(format!("Telegram publish failed for day 12345. {denied}"));
    register_sub(&mut runtime, &first);
    let mut other = make_subscription("ok", 801, "-100801");
    other.last_sync_error = Some("Telegram publish failed for day 12345. connection reset".into());
    register_sub(&mut runtime, &other);
    for minute in [0, 60] {
        let ctx = PublishContext::new(
            &ports,
            &handle,
            &cfg,
            &cooldowns,
            SendLane::Background,
            Utc::now() + Duration::minutes(minute),
        );
        reconcile_missing_subscription_chats(&ctx).await.unwrap();
        runtime.drain_commands();
    }
    let saved = &runtime.persistent.subscriptions["denied"];
    assert!(!saved.enabled);
    assert_eq!(
        saved.last_owner_notified_sync_error.as_deref(),
        Some(TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR)
    );
    assert!(runtime.persistent.subscriptions["ok"].enabled);
    assert_eq!(harness.telegram.recorded_calls().iter().filter(|c| matches!(c,RecordedTelegramCall::SendText{chat_id,text,..} if chat_id=="801" && text.contains("не має права"))).count(),1);
}

#[tokio::test]
async fn verified_text_fallback_respects_privacy_and_does_not_repeat_when_renderer_recovers() {
    for hide in [true, false] {
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let cfg = sample_config();
        let cooldowns = ChatCooldownTracker::new();
        let (mut runtime, handle) = BotRuntimeState::new();
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
        let today = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
        let mut sub = make_subscription("graph", 42, "-10042");
        sub.post_appearance_settings = Some(PostAppearanceSettings {
            show_address_line: !hide,
            custom_address_text: Some("Мій будинок".into()),
            show_outage_times_lines: false,
            ..Default::default()
        });
        let expected = if hide { "" } else { "Мій будинок" };
        assert_eq!(public_address_label(&sub), expected);
        assert_eq!(publication_notice_label(&sub, None, &[]), expected);
        register_sub(&mut runtime, &sub);
        let (raw, root) =
            build_schedule_json(today, None, &[15, 16], &[], None, None, "01.06.2026 12:00");
        let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
        for offline in [true, false] {
            harness.renderer.offline.store(offline, Ordering::Relaxed);
            let result = publish_today_and_tomorrow(
                &ctx,
                &mut sub,
                &raw,
                &root,
                &[today],
                KYIV_TZ,
                PublishDayOptions {
                    current_group_key: Some("GPV1.1"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(result.success);
            assert_eq!(result.main_message_published, offline);
            runtime.drain_commands();
        }
        assert_eq!(*harness.renderer.rendered_labels.lock(), vec![expected]);
        let calls = harness.telegram.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert!(
            matches!(&calls[0], RecordedTelegramCall::SendText{chat_id,text,..} if chat_id=="-10042" && text.contains(":00") && !text.contains("Хрещатик") && text.contains("Мій будинок") != hide)
        );
    }
}

#[tokio::test]
async fn deferred_house_notice_is_revalidated_after_restart_without_new_events() {
    use crate::adapters::SqliteOperationalStoresAdapter;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = sample_config();
    enable_data_api(&mut cfg);
    cfg.bot.data_directory = dir.path().to_string_lossy().into_owned();
    let harness = MockBotHarness::new();
    let mut ports = harness.ports();
    let (mut runtime, handle) = BotRuntimeState::new();
    handle.set_bot_user_id(999_001);
    let mut sub = make_subscription("delayed", 622, "-100622");
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        show_address_line: false,
        ..Default::default()
    });
    register_sub(&mut runtime, &sub);
    let now = Utc::now();
    let personal = DtekDataApiSubscription {
        id: 99,
        user_subscription_id: 99,
        address_id: Some("addr-99".into()),
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "Хрещатик".into(),
        building: "1".into(),
        enabled: true,
        monitoring_active: true,
        last_checked_at: Some(now.to_rfc3339()),
        data_status: Some(DtekDataApiDataStatus {
            status: "current".into(),
            ..DtekDataApiDataStatus::default()
        }),
        state: Some(json!({
            "address_available": true,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "Хрещатик",
                "building": "1"
            },
            "outage": {
                "reported": true,
                "kind": "emergency",
                "reason": "Аварійне відключення",
                "sub_type": "Аварійне відключення",
                "start_text": "10:00",
                "end_text": "14:00"
            }
        })),
        ..DtekDataApiSubscription::default()
    };

    harness.data_api_store.bindings.lock().insert(
        "delayed".into(),
        BotDataApiBinding {
            bot_id: 999_001,
            legacy_subscription_id: "delayed".into(),
            telegram_user_id: 622,
            user_subscription_id: 99,
            address_id: Some("addr-99".into()),
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: sub.street.clone(),
            building: sub.house.clone(),
            last_synchronized_at_utc: now,
            mapping_generation: "g1".into(),
        },
    );
    harness
        .data_api
        .subscriptions
        .lock()
        .insert(622, vec![personal.clone()]);
    use crate::adapters::{SqliteBotStateStoreAdapter, SqliteDataApiStateStoreAdapter};
    use crate::ports::{BotStateStorePort, DataApiStateStorePort};
    let db = cfg.state_db_path();
    SqliteBotStateStoreAdapter::new()
        .save_state(&db, &runtime.persistent)
        .await
        .unwrap();
    SqliteDataApiStateStoreAdapter::new()
        .initialize_change_feed(&db)
        .await
        .unwrap();
    let obs = read_house_outage_observation(&personal).unwrap();
    {
        let storage = SqliteOperationalStoresAdapter::default();
        let claim = storage
            .observe_and_claim_house_outage(
                &db,
                "delayed",
                &house_outage_target(&sub),
                Some(&obs),
                true,
                now,
                false,
                true,
            )
            .await
            .unwrap()
            .unwrap();
        // Uncertain after a crash: never immediately send the same alert.
        assert!(storage
            .due_house_outages(&db, now + Duration::minutes(1))
            .await
            .unwrap()
            .is_empty());
        storage
            .retry_house_outage(&db, &claim, now + Duration::seconds(30))
            .await
            .unwrap();
        let health = storage
            .queue_health(&db, now + Duration::seconds(30))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(health.overdue_house, 1);
    }
    // Rehearse recovery on a consistent SQLite copy. Only the new worker gets the copy
    // and both the Telegram and central API adapters stay offline.
    let original = db;
    let restored = tempfile::tempdir().unwrap();
    cfg.bot.data_directory = restored.path().to_string_lossy().into_owned();
    let db = cfg.state_db_path();
    assert_ne!(original, db);
    {
        let source = rusqlite::Connection::open(&original).unwrap();
        source
            .execute("VACUUM INTO ?1", [db.to_str().unwrap()])
            .unwrap();
        let restored_db = rusqlite::Connection::open(&db).unwrap();
        let check: String = restored_db
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(check, "ok");
    }
    ports.ops_store = Arc::new(SqliteOperationalStoresAdapter::default());
    let cooldowns = ChatCooldownTracker::new();
    let mut cursor = 0;
    let coordinator = HouseOutageCoordinator::new();
    // The central service can rate-limit the second read, after a successful claim.
    harness.data_api.fresh_subscription_errors.lock().extend([
        None,
        Some(crate::test_doubles::MockDataApiError {
            classification: "rate_limit".into(),
            status_code: Some(429),
            retry_after_secs: Some(75),
            message: String::new(),
        }),
    ]);
    for (seconds, expected) in [(29, 0), (30, 0), (104, 0), (105, 1), (120, 1)] {
        let ctx = PublishContext::new(
            &ports,
            &handle,
            &cfg,
            &cooldowns,
            SendLane::Background,
            now + Duration::seconds(seconds),
        );
        let result = house_outages::retry_due_house_outages(&coordinator, &ctx, &mut cursor).await;
        if seconds == 30 {
            assert!(matches!(
                result,
                Err(BotLogicError::DataApi {
                    status_code: Some(429),
                    retry_after_secs: Some(75),
                    ..
                })
            ));
        } else {
            result.unwrap();
        }
        assert_eq!(harness.telegram.recorded_calls().len(), expected);
    }
    assert!(
        matches!(&harness.telegram.recorded_calls()[0],RecordedTelegramCall::SendText{text,..} if !text.contains("Хрещатик"))
    );
    assert!(ports
        .ops_store
        .due_house_outages(&db, now + Duration::minutes(15))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        ports
            .ops_store
            .due_house_outages(&original, now + Duration::minutes(15))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn mykolaiv_withdrawal_edits_once_and_allows_identical_republication() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut cfg = sample_config();
    cfg.bot
        .region_sources
        .insert("mykolaiv_obl".into(), "https://off.energy.mk.ua/".into());
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 12, 14, 13, 44, 0).unwrap();
    let today = local_day_epoch(now.date_naive(), KYIV_TZ);
    let tomorrow = local_day_epoch(now.date_naive().succ_opt().unwrap(), KYIV_TZ);
    let key = tomorrow.to_string();
    let (json, root) = build_schedule_json(
        today,
        Some(tomorrow),
        &[10],
        &[],
        Some(&[1]),
        Some(&[]),
        "14.12.2026 15:44",
    );
    let mut sub = make_subscription("S_MYK", 55, "-100555");
    sub.region_id = "mykolaiv_obl".into();
    sub.is_all_groups_subscription = true;
    sub.group_key = None;
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    let days = [today, tomorrow];
    let res = publish_all_groups_today_and_tomorrow(&ctx, &mut sub, &json, &root, &days, KYIV_TZ)
        .await
        .unwrap();
    assert!(res.success && res.main_message_published);
    runtime.drain_commands();
    let id = sub.day_messages[&key].message_id;
    let original_today = sub.day_messages[&today.to_string()].message_id;
    let mut absent = root.clone();
    absent["fact"]["data"].as_object_mut().unwrap().remove(&key);
    for (confirmed, expected) in [(false, 0), (true, 1), (true, 1)] {
        if confirmed {
            absent["mykolaivWithdrawnDay"] = json!(tomorrow);
        }
        let res = publish_all_groups_today_and_tomorrow(
            &ctx,
            &mut sub,
            &absent.to_string(),
            &absent,
            &[today],
            KYIV_TZ,
        )
        .await
        .unwrap();
        assert!(res.success);
        runtime.drain_commands();
        assert_eq!(harness.telegram.recorded_calls().iter().filter(|c|matches!(c,
            RecordedTelegramCall::EditPhotoMedia{message_id,caption,..} if *message_id==id && caption.contains("15.12.2026") && caption.contains("прибрало")
        )).count(),expected);
        assert_eq!(
            sub.day_messages[&today.to_string()].message_id,
            original_today
        );
        assert_eq!(sub.day_messages.contains_key(&key), !confirmed);
    }
    assert!(
        super::publish::withdrawn_day_key(&absent, KYIV_TZ, now + chrono::Duration::days(1))
            .is_none()
    );
    let res = publish_all_groups_today_and_tomorrow(&ctx, &mut sub, &json, &root, &days, KYIV_TZ)
        .await
        .unwrap();
    assert!(res.success && res.main_message_published);
    assert_ne!(sub.day_messages[&key].message_id, id);
}

#[tokio::test]
async fn regional_selection_ignores_hidden_changes_and_keeps_the_shared_schedule() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let cfg = sample_config();
    let cooldowns = ChatCooldownTracker::new();
    let (mut runtime, handle) = BotRuntimeState::new();
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let day = local_day_epoch(now.date_naive(), KYIV_TZ);
    let mut sub = make_subscription("selected", 55, "-100555");
    sub.is_all_groups_subscription = true;
    sub.group_key = None;
    sub.post_appearance_settings = Some(PostAppearanceSettings {
        selected_group_keys: vec!["GPV2.1".into()],
        ..Default::default()
    });
    register_sub(&mut runtime, &sub);
    let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
    for (hidden, visible, published) in [(15, 17, true), (16, 17, false), (16, 19, true)] {
        let (json, root) = build_schedule_json(
            day,
            None,
            &[hidden],
            &[visible],
            None,
            None,
            "01.06.2026 12:00",
        );
        let (filtered, wire) = super::publish::regional_selection(&sub, &root).unwrap();
        assert_eq!(
            filtered["fact"]["data"][day.to_string()]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert!(wire.contains("GPV2.1") && !wire.contains("GPV1.1"));
        assert_eq!(json, root.to_string());
        let res =
            publish_all_groups_today_and_tomorrow(&ctx, &mut sub, &json, &root, &[day], KYIV_TZ)
                .await
                .unwrap();
        assert!(res.success);
        assert_eq!(res.main_message_published, published);
        runtime.drain_commands();
        assert!(!sub.day_messages[&day.to_string()]
            .group_schedule_summaries_json
            .contains("GPV1.1"));
    }
}
