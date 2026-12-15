//! Feed model replies and the actual Telegram buttons back through the update dispatcher.
use super::{test_config, USER_ID};
use crate::engine::BotEngine;
use crate::ports::{FunnelStage, InlineButton};
use crate::test_doubles::{MockBotHarness, RecordedTelegramCall};
use chrono::Utc;
use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressReply, AssistantGroupCandidate,
    DtekDataApiRegionSchedule, DtekDataApiSubscription, DtekDataApiUser,
};
use dtek_core::time::{local_day_epoch, KYIV_TZ};
use serde_json::{json, Value};

const BOT_ID: i64 = 123456;
type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(super) fn kyiv_fact() -> Value {
    let today = local_day_epoch(Utc::now().with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    let hours = (1..=24)
        .map(|h| (h.to_string(), json!("yes")))
        .collect::<serde_json::Map<_, _>>();
    json!({"data": {today.to_string(): {"GPV3.2": hours}}})
}

fn setup() -> (MockBotHarness, BotEngine) {
    let harness = MockBotHarness::new();
    let mut config = test_config();
    config.data_api.enabled = true;
    config.data_api.base_url = "https://mock.invalid".into();
    config.data_api.service_token = "mock".into();
    harness.data_api.users.lock().insert(
        USER_ID,
        DtekDataApiUser {
            id: USER_ID,
            telegram_id: USER_ID,
            enabled: true,
            address_limit: 3,
            ..Default::default()
        },
    );
    harness.data_api.regions.lock().insert(
        "dtek-kyiv".into(),
        DtekDataApiRegionSchedule {
            source_id: "dtek-kyiv".into(),
            region: "kyiv".into(),
            snapshot_id: 1,
            observed_at: Utc::now().to_rfc3339(),
            fact: kyiv_fact(),
            preset: json!({"sch_names": {"GPV3.2": "Група 3.2"}}),
            ..Default::default()
        },
    );
    let bot = BotEngine::new(config, harness.ports());
    bot.runtime_state().borrow_mut().set_bot_user_id(BOT_ID);
    (harness, bot)
}

async fn ask(bot: &BotEngine, text: &str) -> TestResult {
    let update = serde_json::from_value(json!({"update_id": 1, "message": {
        "message_id": 1, "chat": {"id": USER_ID, "type": "private"},
        "from": {"id": USER_ID}, "text": format!("/ask {text}")
    }}))?;
    bot.process_single_update(&update, BOT_ID).await?;
    Ok(())
}

async fn tap(bot: &BotEngine, harness: &MockBotHarness, prefix: &str) -> TestResult {
    let calls = harness.telegram.recorded_calls();
    let (message_id, rows) = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            RecordedTelegramCall::EditInlineKeyboard {
                chat_id,
                message_id,
                rows,
                ..
            } if *chat_id == USER_ID => Some((*message_id, rows)),
            RecordedTelegramCall::SendInlineKeyboard { chat_id, rows, .. }
                if *chat_id == USER_ID =>
            {
                // The mock does not attach the sent message id to its call log.
                let session = bot.runtime_state().borrow();
                let id = session
                    .persistent
                    .setup_sessions
                    .get(&USER_ID.to_string())
                    .and_then(|s| s.setup_wizard_message_id)
                    .unwrap_or_else(|| {
                        harness
                            .telegram
                            .next_message_id
                            .load(std::sync::atomic::Ordering::SeqCst)
                            - 1
                    });
                Some((id, rows))
            }
            _ => None,
        })
        .ok_or_else(|| format!("no keyboard for {prefix}: {calls:?}"))?;
    let callback = rows
        .iter()
        .flatten()
        .find_map(|button| match button {
            InlineButton::Callback { data, .. } if data.starts_with(prefix) => Some(data),
            _ => None,
        })
        .ok_or_else(|| format!("no button for {prefix} on {rows:?}"))?;
    let update = serde_json::from_value(json!({"update_id": calls.len() + 2, "callback_query": {
        "id": prefix, "from": {"id": USER_ID}, "data": callback,
        "message": {"message_id": message_id, "chat": {"id": USER_ID, "type": "private"}}
    }}))?;
    bot.process_single_update(&update, BOT_ID).await?;
    Ok(())
}

fn assert_saved(harness: &MockBotHarness, bot: &BotEngine, binding: Option<i64>) -> TestResult {
    let saved = harness.state_store.state.lock();
    let state = saved.as_ref().ok_or("missing persistent state")?;
    assert!(
        state.setup_sessions.is_empty(),
        "unfinished setup step: {:?}",
        state
            .setup_sessions
            .get(&USER_ID.to_string())
            .map(|s| s.step)
    );
    assert_eq!(state.subscriptions.len(), 1);
    let sub = state
        .subscriptions
        .values()
        .next()
        .ok_or("missing subscription")?;
    assert_eq!(sub.owner_user_id, USER_ID);
    assert_eq!(sub.channel_chat_id, USER_ID.to_string());
    assert!(sub.enabled);
    assert_eq!(sub.region_id, "kyiv");
    assert_eq!(sub.group_key.as_deref(), Some("GPV3.2"));
    assert_eq!(sub.is_group_only(), binding.is_none());
    let runtime = bot.runtime_state().borrow();
    assert!(runtime.persistent.setup_sessions.is_empty());
    assert!(runtime
        .persistent
        .subscriptions
        .contains_key(&sub.subscription_id));
    if let Some(id) = binding {
        assert_eq!(
            (sub.street.as_str(), sub.house.as_str()),
            ("вул. Хрещатик", "1")
        );
        assert_eq!(sub.selected_line_id, "1");
        assert!(sub.manual_group_key.is_none());
        assert_eq!(
            runtime.data_api_saved_bindings[&sub.subscription_id].user_subscription_id,
            id
        );
        assert_eq!(harness.data_api.subscriptions.lock()[&USER_ID].len(), 1);
    } else {
        assert_eq!(sub.manual_group_key.as_deref(), Some("GPV3.2"));
        assert!(runtime.data_api_saved_bindings.is_empty());
        assert!(harness.data_api.subscriptions.lock().is_empty());
    }
    let funnel = sub
        .assistant_funnel_id
        .as_ref()
        .ok_or("missing assistant funnel")?;
    assert_eq!(
        harness
            .assistant
            .funnel_events
            .lock()
            .iter()
            .filter(|(stage, owner, id)| *stage == FunnelStage::SetupSaved
                && *owner == USER_ID
                && id == funnel)
            .count(),
        1
    );
    Ok(())
}

async fn propose_group(bot: &BotEngine, harness: &MockBotHarness) -> TestResult {
    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Графік групи 3.2".into(),
        address: None,
        group: Some(AssistantGroupCandidate {
            source_id: "dtek-kyiv".into(),
            group: "GPV3.2".into(),
        }),
        choices: None,
        clear_previous_actions: false,
    });
    ask(bot, "Підключи групу 3.2 у Києві").await?;
    tap(bot, harness, "asst:grp:private:").await
}

#[tokio::test]
async fn assistant_private_group_subscription() -> TestResult {
    let (harness, bot) = setup();
    propose_group(&bot, &harness).await?;
    assert!(bot
        .runtime_state()
        .borrow()
        .persistent
        .subscriptions
        .is_empty());
    tap(&bot, &harness, "setup:group:1").await?;
    assert_saved(&harness, &bot, None)
}

#[tokio::test]
async fn assistant_reselect_group_shows_fresh_confirmation() -> TestResult {
    let (harness, bot) = setup();
    propose_group(&bot, &harness).await?;
    tap(&bot, &harness, "setup:back:now").await?;
    tap(&bot, &harness, "setup:group:1").await?;
    assert!(bot
        .runtime_state()
        .borrow()
        .persistent
        .subscriptions
        .is_empty());
    tap(&bot, &harness, "setup:group:1").await?;
    assert_saved(&harness, &bot, None)
}

#[tokio::test]
async fn assistant_private_group_removed_before_confirmation_is_not_saved() -> TestResult {
    let (harness, bot) = setup();
    propose_group(&bot, &harness).await?;
    // The older number is still in the preset, but missing from the new official list.
    let today = local_day_epoch(Utc::now().with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
    harness
        .data_api
        .regions
        .lock()
        .get_mut("dtek-kyiv")
        .ok_or("missing region")?
        .fact = json!({"data": {today.to_string(): {"GPV18.1": {"1": "yes"}}}});
    tap(&bot, &harness, "setup:group:1").await?;
    assert!(bot
        .runtime_state()
        .borrow()
        .persistent
        .subscriptions
        .is_empty());
    assert!(harness
        .state_store
        .state
        .lock()
        .as_ref()
        .is_none_or(|s| s.subscriptions.is_empty()));
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(call,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == &USER_ID.to_string() && text.contains("групи більше немає")
        )));
    Ok(())
}

fn confirmed_line(key: &str) -> Value {
    json!({"address_available": true, "schedule_applicable": true, "lines": [
        {"id":"1", "label":"Лінія 1", "group":key}
    ]})
}

async fn confirm_address(bot: &BotEngine, harness: &MockBotHarness) -> TestResult {
    confirm_address_for(bot, harness, "asst:addr:private:").await
}

async fn confirm_address_for(
    bot: &BotEngine,
    harness: &MockBotHarness,
    destination: &str,
) -> TestResult {
    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Графік будинку".into(),
        address: Some(AssistantAddressCandidate {
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: "вул. Хрещатик".into(),
            building: "1".into(),
        }),
        group: None,
        choices: None,
        clear_previous_actions: false,
    });
    ask(bot, "Підключи Київ, вул. Хрещатик, 1").await?;
    tap(bot, harness, destination).await?;
    tap(bot, harness, "setup:confirm:ok").await?;
    assert!(bot
        .runtime_state()
        .borrow()
        .persistent
        .subscriptions
        .is_empty());
    Ok(())
}

fn saved_address(group: &str) -> (MockBotHarness, BotEngine) {
    let (harness, bot) = setup();
    harness.data_api.subscriptions.lock().insert(
        USER_ID,
        vec![DtekDataApiSubscription {
            id: 17,
            user_subscription_id: 17,
            source_id: "dtek-kyiv".into(),
            street: "вул. Хрещатик".into(),
            building: "1".into(),
            enabled: true,
            monitoring_active: true,
            state: Some(confirmed_line(group)),
            ..Default::default()
        }],
    );
    (harness, bot)
}

#[tokio::test]
async fn assistant_private_saved_address_subscription() -> TestResult {
    let (harness, bot) = saved_address("GPV3.2");
    confirm_address(&bot, &harness).await?;
    tap(&bot, &harness, "setup:group_confirm:ok").await?;
    assert_saved(&harness, &bot, Some(17))
}

#[tokio::test]
async fn assistant_private_address_rechecks_changed_line_before_binding() -> TestResult {
    let (harness, bot) = saved_address("GPV3.1");
    confirm_address(&bot, &harness).await?;
    harness
        .data_api
        .subscriptions
        .lock()
        .get_mut(&USER_ID)
        .ok_or("missing address")?[0]
        .state = Some(confirmed_line("GPV3.2"));
    tap(&bot, &harness, "setup:group_confirm:ok").await?;
    {
        let state = bot.runtime_state().borrow();
        assert!(state.persistent.subscriptions.is_empty());
        assert_eq!(
            state.persistent.setup_sessions[&USER_ID.to_string()].setup_suggested_group_key,
            "GPV3.2"
        );
    }
    tap(&bot, &harness, "setup:group_confirm:ok").await?;
    assert_saved(&harness, &bot, Some(17))
}

#[tokio::test]
async fn assistant_private_new_address_retries_without_duplicates() -> TestResult {
    let (harness, bot) = setup();
    *harness.data_api.setup_building.lock() = Some(DtekDataApiSubscription {
        source_id: "dtek-kyiv".into(),
        street: "вул. Хрещатик".into(),
        building: "1".into(),
        state: Some(confirmed_line("GPV3.2")),
        ..Default::default()
    });
    confirm_address(&bot, &harness).await?;
    tap(&bot, &harness, "setup:group_confirm:ok").await?;
    // MockDataApiPort creates an empty row first. Let the operator populate it.
    assert!(bot
        .runtime_state()
        .borrow()
        .persistent
        .subscriptions
        .is_empty());
    {
        let mut subscriptions = harness.data_api.subscriptions.lock();
        let rows = subscriptions
            .get_mut(&USER_ID)
            .ok_or("address was not created")?;
        assert_eq!(rows.len(), 1);
        rows[0].state = Some(confirmed_line("GPV3.2"));
    }
    tap(&bot, &harness, "setup:group_confirm:choose_line").await?;
    tap(&bot, &harness, "setup:group_confirm:ok").await?;
    assert_saved(&harness, &bot, Some(1))
}

#[tokio::test]
async fn assistant_new_house_preview_keeps_both_lines_without_creating_a_subscription() -> TestResult
{
    let (harness, bot) = setup();
    *harness.data_api.setup_building.lock() = Some(DtekDataApiSubscription {
        source_id: "dtek-kyiv".into(),
        street: "вул. Хрещатик".into(),
        building: "1".into(),
        state: Some(json!({"schedule_applicable":true,"lines":[
            {"id":"a","group":"GPV3.1","label":"Лінія А"},
            {"id":"b","group":"GPV3.2","label":"Лінія Б"}
        ]})),
        ..Default::default()
    });
    confirm_address(&bot, &harness).await?;
    let st = bot.runtime_state().borrow();
    let session = &st.persistent.setup_sessions[&USER_ID.to_string()];
    assert!(session.setup_suggested_group_key.is_empty());
    assert!(session.setup_line_id.is_empty());
    assert!(harness.telegram.recorded_calls().iter().any(|call| matches!(call,
        RecordedTelegramCall::EditInlineKeyboard { rows, .. } | RecordedTelegramCall::SendInlineKeyboard { rows, .. }
            if rows.iter().flatten().filter(|b| matches!(b, InlineButton::Callback { data, .. } if data.starts_with("setup:group_confirm:line"))).count() == 2)));
    assert!(st.persistent.subscriptions.is_empty());
    assert!(harness
        .data_api
        .subscriptions
        .lock()
        .values()
        .all(Vec::is_empty));
    Ok(())
}

#[tokio::test]
async fn empty_group_catalog_allows_back_to_region() -> TestResult {
    let (harness, bot) = setup();
    propose_group(&bot, &harness).await?;
    harness.data_api.regions.lock().clear();
    tap(&bot, &harness, "setup:back:now").await?;
    tap(&bot, &harness, "setup:back:now").await?;
    let runtime = bot.runtime_state().borrow();
    let session = &runtime.persistent.setup_sessions[&USER_ID.to_string()];
    assert_eq!(session.step, dtek_core::models::SetupStep::AwaitRegion);
    assert!(session.setup_manual_group_key.is_empty() && session.group_candidates.is_empty());
    assert!(runtime.persistent.subscriptions.is_empty());
    Ok(())
}

#[tokio::test]
async fn changed_group_revokes_link_without_instructing_user_to_reuse_it() -> TestResult {
    let (harness, bot) = saved_address("GPV3.1");
    confirm_address_for(&bot, &harness, "asst:addr:channel:").await?;
    tap(&bot, &harness, "setup:group_confirm:ok").await?;
    let code = bot.runtime_state().borrow().persistent.setup_sessions[&USER_ID.to_string()]
        .channel_link_code
        .clone();
    assert!(!code.is_empty());
    harness
        .data_api
        .subscriptions
        .lock()
        .get_mut(&USER_ID)
        .ok_or("missing address")?[0]
        .state = Some(confirmed_line("GPV3.2"));
    let update = serde_json::from_value(json!({"update_id": 100, "channel_post": {
        "message_id": 123, "chat": {"id": -1008456, "type": "channel"},
        "text": format!("/link {code}")
    }}))?;
    bot.process_single_update(&update, BOT_ID).await?;
    let state = bot.runtime_state().borrow();
    let session = &state.persistent.setup_sessions[&USER_ID.to_string()];
    assert_eq!(
        session.step,
        dtek_core::models::SetupStep::AwaitAddressGroupConfirmation
    );
    assert!(session.channel_link_code.is_empty());
    assert_eq!(session.setup_suggested_group_key, "GPV3.2");
    assert!(state.persistent.subscriptions.is_empty());
    assert!(!harness.telegram.recorded_calls().iter().any(|call| matches!(call,
        RecordedTelegramCall::SendText { text, .. } | RecordedTelegramCall::SendReplyKeyboard { text, .. } if text.contains("Код залишається чинним"))));
    Ok(())
}
