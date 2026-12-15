use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressChoice, AssistantAddressChoices,
    AssistantAddressReply, AssistantGroupCandidate, ChannelSubscriptionState, SetupSessionState,
    SetupStep,
};

use crate::assistant::mode::start_assistant_typing_with_interval;
use crate::assistant::{
    classify_local_assistant_help, enter_assistant_mode, handle_ask_or_gpt_command,
    handle_assistant_command, leave_assistant_mode_for_navigation,
    looks_like_standalone_address_candidate, normalize_address_wizard_city,
    normalize_address_wizard_house, normalize_address_wizard_street, reset_assistant_conversation,
    resolve_assistant_availability_issue, resolve_openai_availability_issue,
    shorten_assistant_choice_label, try_handle_address_wizard, try_handle_assistant_callback,
    try_handle_assistant_control, try_handle_assistant_free_text, try_handle_intent_routing,
    try_handle_local_assistant_help, try_handle_setup_help, try_parse_address_wizard_result,
    try_parse_intent_routing_result, try_record_assistant_first_delivery, AssistantCallbackOutcome,
    AssistantCallbackRequest, AssistantCommandInput, AssistantContext, AssistantControlOutcome,
    AssistantRuntime, FreeTextRoutingOutcome, LocalAssistantHelpKind,
    ASSISTANT_ADDR_CALLBACK_PREFIX, ASSISTANT_CHOICE_CALLBACK_PREFIX,
    ASSISTANT_GRP_CALLBACK_PREFIX,
};
use crate::parsing::{
    ASSISTANT_EXIT_BUTTON, ASSISTANT_NEW_CHAT_BUTTON, MAIN_MENU_ASSISTANT_BUTTON,
};
use crate::ports::{BotRuntimeConfig, FunnelStage, InlineButton};
use crate::state::{BotRuntimeState, StateHandle};
use crate::test_doubles::{MockBotHarness, RecordedTelegramCall};

#[path = "setup_tests.rs"]
mod setup_tests;

const ADMIN_ID: i64 = 1001;
const USER_ID: i64 = 2002;

fn test_config() -> BotRuntimeConfig {
    let mut config = BotRuntimeConfig::default();
    config.bot.bot_token = "123456:TEST_TOKEN".to_string();
    config.bot.admin_user_ids = vec![ADMIN_ID];
    config.bot.open_ai_enabled = true;
    config.bot.open_ai_api_key = "sk-test-key".to_string();
    config.bot.open_ai_model = "gpt-5.2".to_string();
    config.bot.open_ai_assistant_enabled = true;
    config.bot.open_ai_intent_routing_enabled = true;
    config.bot.open_ai_address_wizard_enabled = true;
    config.bot.open_ai_assistant_auto_reply_on_free_text = true;
    config.bot.region_sources.insert(
        "kyiv".to_string(),
        "https://dtek-kem.com.ua/ua/shutdowns".to_string(),
    );
    config.bot.region_sources.insert(
        "kyiv_obl".to_string(),
        "https://dtek-krem.com.ua/ua/shutdowns".to_string(),
    );
    config
}

fn new_runtime() -> (
    Rc<RefCell<BotRuntimeState>>,
    StateHandle,
    Rc<RefCell<AssistantRuntime>>,
) {
    let (rt, handle) = BotRuntimeState::new();
    (
        Rc::new(RefCell::new(rt)),
        handle,
        Rc::new(RefCell::new(AssistantRuntime::new())),
    )
}

#[tokio::test]
async fn assistant_availability_mode_enter_ask_reset_and_exit() {
    let mut disabled_cfg = test_config();
    disabled_cfg.bot.open_ai_enabled = false;
    assert!(resolve_openai_availability_issue(&disabled_cfg.bot).is_some());
    assert!(resolve_assistant_availability_issue(&disabled_cfg.bot).is_some());

    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();

    // Active setup session gets retired upon entering assistant mode
    state.borrow_mut().upsert_setup_session(SetupSessionState {
        user_id: USER_ID,
        chat_id: USER_ID,
        step: SetupStep::AwaitStreet,
        ..SetupSessionState::default()
    });

    // Enter via 🤖 GPT-помічник button
    let enter = try_handle_assistant_control(
        &state,
        &assistant,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        MAIN_MENU_ASSISTANT_BUTTON,
    )
    .await;
    assert!(matches!(enter, Ok(AssistantControlOutcome::Handled)));
    assert!(state.borrow().is_assistant_mode_enabled(USER_ID));
    assert!(!state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&USER_ID.to_string()));

    let has_assistant_kb = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendReplyKeyboard { buttons, .. }
                if buttons.contains(&ASSISTANT_NEW_CHAT_BUTTON.to_string())
                    && buttons.contains(&ASSISTANT_EXIT_BUTTON.to_string())
        )
    });
    assert!(has_assistant_kb);

    // Ask via /ask with args -> triggers typing indicator + assistant reply
    let ask = handle_ask_or_gpt_command(
        &state,
        &assistant,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        "Коли наступне відключення?",
    )
    .await;
    assert!(matches!(ask, Ok(AssistantControlOutcome::Handled)));

    // Reset via 🆕 Новий діалог
    let reset = try_handle_assistant_control(
        &state,
        &assistant,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        ASSISTANT_NEW_CHAT_BUTTON,
    )
    .await;
    assert!(matches!(reset, Ok(AssistantControlOutcome::Handled)));
    assert_eq!(*harness.assistant.reset_users.lock(), vec![USER_ID]);
    assert!(harness.telegram.recorded_calls().iter().any(|call| {
        matches!(call, RecordedTelegramCall::SendReplyKeyboard { text, .. }
            if text.contains("Помічник більше не враховує")
            && text.contains("Повідомлення в Telegram і ваші підписки збережено"))
    }));

    // Also test explicit /newchat reset
    assert!(
        reset_assistant_conversation(&state, &assistant, &ports, &config, USER_ID, USER_ID)
            .await
            .is_ok()
    );
    assert_eq!(harness.assistant.reset_users.lock().len(), 2);

    // Exit via 🏠 Головне меню
    let exit = try_handle_assistant_control(
        &state,
        &assistant,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        ASSISTANT_EXIT_BUTTON,
    )
    .await;
    assert!(matches!(
        exit,
        Ok(AssistantControlOutcome::ReturnToMainMenu { notice: None })
    ));
    assert!(!state.borrow().is_assistant_mode_enabled(USER_ID));

    // Direct enter_assistant_mode when disabled returns ReturnToMainMenu with notice
    let blocked = enter_assistant_mode(&state, &ports, &disabled_cfg, USER_ID, USER_ID).await;
    assert!(matches!(
        blocked,
        Ok(AssistantControlOutcome::ReturnToMainMenu { notice: Some(_) })
    ));
}

#[tokio::test]
async fn assistant_setup_buttons_prefix_exactly_one_reply_and_reset_on_navigation() {
    const ADDRESS: &str = "📍 За адресою";
    const GROUP: &str = "🔢 За групою";
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();

    // MockAssistantPort echoes the exact model input, so replies also reveal a
    // stray model request made while handling a local keyboard button.
    let replies = || {
        harness
            .telegram
            .recorded_calls()
            .into_iter()
            .filter_map(|call| match call {
                RecordedTelegramCall::SendText { text, .. } => text
                    .strip_prefix("Відповідь помічника на: ")
                    .map(str::to_owned),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let press = async |button: &str| {
        let before = replies();
        let result = try_handle_assistant_control(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, button,
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(AssistantControlOutcome::Handled
                    | AssistantControlOutcome::ReturnToMainMenu { .. })
            ),
            "unhandled button: {button}"
        );
        assert_eq!(replies(), before, "button called the model: {button}");
    };
    let send = async |question: &str, expected: &str| {
        let mut expected_replies = replies();
        expected_replies.push(expected.to_string());
        let result = try_handle_assistant_free_text(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, question,
        )
        .await;
        assert!(
            matches!(result, Ok(FreeTextRoutingOutcome::HandledByAssistant)),
            "not routed to the assistant: {question}"
        );
        assert_eq!(replies(), expected_replies);
    };

    press(MAIN_MENU_ASSISTANT_BUTTON).await;
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(
            call,
            RecordedTelegramCall::SendReplyKeyboard { chat_id: USER_ID, buttons, .. }
                if buttons.iter().any(|b| b == ADDRESS) && buttons.iter().any(|b| b == GROUP)
        )));
    press(GROUP).await;
    let timed_question = "Коли вимкнуть світло о 18:00?";
    send(timed_question, timed_question).await;
    let follow_up = "Коли вимкнуть світло?";
    for (button, input, expected) in [
        (
            ADDRESS,
            "Київ, Хрещатик, 1",
            "Додай адресу: Київ, Хрещатик, 1",
        ),
        (ADDRESS, "Київ", "Додай адресу: Київ"),
        (GROUP, "Київ, 8.1", "Додай групу: Київ, 8.1"),
    ] {
        press(button).await;
        send(input, expected).await;
        send(follow_up, follow_up).await;
    }

    press(GROUP).await;
    press(ASSISTANT_NEW_CHAT_BUTTON).await;
    send(follow_up, follow_up).await;
    press(ADDRESS).await;
    press(ASSISTANT_EXIT_BUTTON).await;
    assert!(!state.borrow().is_assistant_mode_enabled(USER_ID));
    press(MAIN_MENU_ASSISTANT_BUTTON).await;
    send(follow_up, follow_up).await;
}

#[tokio::test]
async fn explicit_add_requests_outside_assistant_mode_reach_the_model_unchanged() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();
    for question in [
        "Додай адресу Київ, Хрещатик, 1",
        "Додай адресу Київ, Хрещатик",
        "Додай групу 8.1 у Києві",
    ] {
        assert!(!state.borrow().is_assistant_mode_enabled(USER_ID));
        let result = try_handle_assistant_free_text(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, question,
        )
        .await;
        assert!(matches!(
            result,
            Ok(FreeTextRoutingOutcome::HandledByAssistant)
        ));
        assert!(harness
            .telegram
            .recorded_calls()
            .iter()
            .any(|call| matches!(
                call, RecordedTelegramCall::SendText { text, .. }
                    if text == &format!("Відповідь помічника на: {question}")
            )));
    }
}

#[test]
fn address_hints_are_private_valid_distinct_and_bounded() {
    use super::mode::address_hints;
    use dtek_core::models::BotPersistentState;

    let config = test_config();
    let mut state = BotPersistentState::default();
    let home = ChannelSubscriptionState {
        owner_user_id: USER_ID,
        enabled: true,
        region_id: "kyiv".into(),
        city: "Київ".into(),
        street: "Хрещатик".into(),
        house: "15".into(),
        manual_group_key: Some("1.1".into()),
        ..ChannelSubscriptionState::default()
    };
    for (id, sub) in [
        ("home", home.clone()),
        (
            "copy",
            ChannelSubscriptionState {
                street: " хрещатик ".into(),
                ..home.clone()
            },
        ),
        (
            "other",
            ChannelSubscriptionState {
                owner_user_id: ADMIN_ID,
                house: "2".into(),
                ..home.clone()
            },
        ),
        (
            "paused",
            ChannelSubscriptionState {
                enabled: false,
                house: "3".into(),
                ..home.clone()
            },
        ),
        (
            "group",
            ChannelSubscriptionState {
                street: String::new(),
                house: String::new(),
                ..home.clone()
            },
        ),
        (
            "all",
            ChannelSubscriptionState {
                is_all_groups_subscription: true,
                house: "4".into(),
                ..home.clone()
            },
        ),
        (
            "bad",
            ChannelSubscriptionState {
                house: "5\n6".into(),
                ..home.clone()
            },
        ),
        (
            "unsupported",
            ChannelSubscriptionState {
                region_id: "unknown".into(),
                ..home.clone()
            },
        ),
    ] {
        state.subscriptions.insert(id.into(), sub);
    }
    let private =
        |state: &BotPersistentState| address_hints(state, &config, USER_ID, USER_ID, false);
    let hints = private(&state);
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].source_id, "dtek-kyiv");
    assert!(hints[0].settlement.is_empty());
    assert_eq!(hints[0].building, "15");
    assert!(address_hints(&state, &config, USER_ID, USER_ID, true).is_empty());
    assert!(address_hints(&state, &config, USER_ID, -10, false).is_empty());
    let groups = super::mode::group_hints(&state, &config, USER_ID, USER_ID, false);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group, "GPV1.1");
    assert!(super::mode::group_hints(&state, &config, USER_ID, -10, false).is_empty());
    assert!(super::mode::group_hints(&state, &config, USER_ID, USER_ID, true).is_empty());
    for n in 100..140 {
        state.subscriptions.insert(
            n.to_string(),
            ChannelSubscriptionState {
                house: n.to_string(),
                ..home.clone()
            },
        );
    }
    assert_eq!(private(&state).len(), 30);
}

#[tokio::test]
async fn short_address_details_require_a_fresh_matching_prompt_in_the_same_chat() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();
    let ask = async |text: &str| {
        *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
            text: text.to_owned(),
            address: None,
            group: None,
            choices: None,
            clear_previous_actions: true,
        });
        let result = handle_ask_or_gpt_command(
            &state,
            &assistant,
            &ports,
            &config,
            USER_ID,
            USER_ID,
            "Додай адресу Київ, Хрещатик",
        )
        .await;
        assert!(result.is_ok());
        *harness.assistant.next_reply.lock() = None;
    };
    let send = async |user: i64, input: &str, handled: bool| {
        let result =
            try_handle_assistant_free_text(&state, &assistant, &ports, &config, user, user, input)
                .await;
        assert!(result.is_ok());
        assert_eq!(
            matches!(result, Ok(FreeTextRoutingOutcome::HandledByAssistant)),
            handled,
            "{input}"
        );
    };
    let building = "Для пошуку уточніть номер будинку.";
    send(USER_ID, "15", false).await;
    ask(building).await;
    send(ADMIN_ID, "15", false).await;
    send(USER_ID, "15", true).await;
    send(USER_ID, "15", false).await;
    ask(building).await;
    send(USER_ID, "12-А", true).await;
    ask(building).await;
    send(USER_ID, "12345", false).await;
    ask("Вкажіть населений пункт.").await;
    send(USER_ID, "Київ", true).await;
    ask("Уточніть дату відключень.").await;
    send(USER_ID, "15", false).await;
    ask(building).await;
    if let Some(p) = assistant.borrow_mut().pending_detail.get_mut(&USER_ID) {
        p.expires = Utc::now();
    }
    send(USER_ID, "15", false).await;
    ask(building).await;
    assert!(
        leave_assistant_mode_for_navigation(&state, &assistant, &ports, USER_ID)
            .await
            .is_ok()
    );
    send(USER_ID, "15", false).await;
}

#[tokio::test]
async fn typed_selection_uses_the_live_choices_and_clarifies_conflicting_house_numbers() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();
    let send = async |input: &str| {
        let result = try_handle_assistant_free_text(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, input,
        )
        .await;
        assert!(
            matches!(result, Ok(FreeTextRoutingOutcome::HandledByAssistant)),
            "{input}"
        );
    };
    let option = |number: &str| AssistantAddressChoice {
        label: format!("Хрещатик, {number}"),
        address: Some(AssistantAddressCandidate {
            source_id: "dtek-kyiv".into(),
            settlement: String::new(),
            street: "Хрещатик".into(),
            building: number.into(),
        }),
        follow_up: None,
    };
    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Оберіть адресу".into(),
        address: None,
        group: None,
        choices: Some(AssistantAddressChoices {
            prompt: "Оберіть адресу".into(),
            options: vec![option("2"), option("15А")],
        }),
        clear_previous_actions: true,
    });
    send("Додай адресу Київ, Хрещатик, 15").await;
    *harness.assistant.next_reply.lock() = None;
    send("2").await;
    assert!(harness
        .telegram
        .recorded_calls()
        .iter()
        .any(|call| matches!(
            call, RecordedTelegramCall::SendText {text, ..} if text.contains("варіант 1")
        )));
    for (input, house) in [
        ("другий варіант", "15А"),
        ("1", "2"),
        ("15-А", "15А"),
        ("варіант 2", "15А"),
    ] {
        send(input).await;
        let calls = harness.telegram.recorded_calls();
        let last = calls.iter().rev().find_map(|call| match call {
            RecordedTelegramCall::SendInlineKeyboard { text, .. } => Some(text),
            _ => None,
        });
        assert!(last.is_some_and(|text| text.ends_with(&format!("Хрещатик, {house}"))));
    }
    if let Some(p) = assistant.borrow_mut().choice_proposals.get_mut(&USER_ID) {
        p.expires_at_utc = Utc::now();
    }
    let stale = try_handle_assistant_free_text(
        &state, &assistant, &ports, &config, USER_ID, USER_ID, "1",
    )
    .await;
    assert!(matches!(stale, Ok(FreeTextRoutingOutcome::NotHandled)));
}

#[tokio::test]
async fn planning_request_and_adhoc_assistant_failure_offer_manual_controls() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();
    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: String::new(),
        address: None,
        group: None,
        choices: None,
        clear_previous_actions: false,
    });
    for (question, expected) in [
        (
            "Розплануй мій день з урахуванням відключень",
            "Можу показати графік",
        ),
        ("Коли найближче відключення?", "без GPT"),
    ] {
        let result = handle_ask_or_gpt_command(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, question,
        )
        .await;
        assert!(matches!(result, Ok(AssistantControlOutcome::Handled)));
        assert!(harness.telegram.recorded_calls().iter().any(|call| {
            matches!(call, RecordedTelegramCall::SendInlineKeyboard { text, rows, .. }
                if text.contains(expected)
                    && rows.iter().flatten().any(|button| matches!(button, InlineButton::Callback { text, data }
                        if text == "➕ Додати адресу" && data == "manage:add:0"))
                    && rows.iter().flatten().any(|button| matches!(button, InlineButton::Callback { text, data }
                        if text == "🔢 Знаю свою групу" && data == "manage:known_group:0")))
        }), "{question}");
    }
}

#[tokio::test]
async fn assistant_all_scope_guard_blocks_non_admin_and_allows_admin() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();
    let ctx = AssistantContext {
        state: &state,
        assistant: &assistant,
        ports: &ports,
        config: &config,
    };

    // Non-admin using @all is rejected before hitting AssistantPort
    let res_user = handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(USER_ID, USER_ID, "@all який стан сервісу?"),
    )
    .await;
    assert!(matches!(res_user, Ok(true)));
    assert!(harness.assistant.funnel_events.lock().is_empty());

    let rejected_msg = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == &USER_ID.to_string()
                    && text.contains("Загальна база доступна адміністратору")
        )
    });
    assert!(rejected_msg);

    // Even an admin's request cannot forward a private answer to a group or another user.
    for chat in [-123, USER_ID] {
        let result = handle_assistant_command(
            ctx,
            AssistantCommandInput::simple(chat, ADMIN_ID, "@all який стан сервісу?"),
        )
        .await;
        assert!(matches!(result, Ok(true)));
        assert!(matches!(
            harness.telegram.recorded_calls().last(),
            Some(RecordedTelegramCall::SendText { text, .. })
                if text.contains("у приватному чаті") && !text.contains("стан сервісу")
        ));
    }
    assert!(harness.assistant.funnel_events.lock().is_empty());

    // Admin using @all succeeds and gets prefixed service-wide question
    let res_admin = handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(ADMIN_ID, ADMIN_ID, "@all який стан сервісу?"),
    )
    .await;
    assert!(matches!(res_admin, Ok(true)));

    let admin_answered = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendText { chat_id, text, .. }
                if chat_id == &ADMIN_ID.to_string()
                    && text.contains("Загальний огляд сервісу: який стан сервісу?")
        )
    });
    assert!(admin_answered);
}

#[tokio::test]
async fn assistant_change_requests_keep_the_question_and_stay_private_even_without_ai() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut config = test_config();
    config.bot.open_ai_enabled = false;
    config.bot.open_ai_intent_routing_enabled = false;
    config.bot.open_ai_assistant_auto_reply_on_free_text = false;
    config.bot.open_ai_address_wizard_enabled = false;
    let (state, _handle, assistant) = new_runtime();
    let ctx = AssistantContext {
        state: &state,
        assistant: &assistant,
        ports: &ports,
        config: &config,
    };
    for (chat, handled) in [(-123, false), (USER_ID, true)] {
        let outcome = try_handle_assistant_free_text(
            &state, &assistant, &ports, &config, chat, USER_ID,
            "Що змінилося на завтра для групи 2.1?",
        )
        .await;
        if handled {
            assert!(matches!(outcome, Ok(FreeTextRoutingOutcome::HandledByAssistant)));
            assert!(matches!(
                harness.telegram.recorded_calls().last(),
                Some(RecordedTelegramCall::SendInlineKeyboard { chat_id: USER_ID, text, .. })
                    if text.contains("Група 2.1")
            ));
        } else {
            assert!(matches!(outcome, Ok(FreeTextRoutingOutcome::NotHandled)));
            assert!(harness.telegram.recorded_calls().is_empty());
        }
    }
    for chat in [USER_ID, -123] {
        let input = AssistantCommandInput::simple(
            chat,
            USER_ID,
            "Що змінилось у графіку на завтра для групи 2.1?",
        );
        assert!(matches!(handle_assistant_command(ctx, input).await, Ok(true)));
    }
    let calls = harness.telegram.recorded_calls();
    assert!(calls.iter().any(|call| matches!(
        call,
        RecordedTelegramCall::SendInlineKeyboard { chat_id: USER_ID, text, .. }
            if text.contains("Група 2.1") && text.contains("немає підтверджених змін")
    )));
    assert!(calls.iter().any(|call| matches!(
        call,
        RecordedTelegramCall::SendText { chat_id, text, .. }
            if chat_id == "-123" && text.contains("у приватному чаті") && !text.contains("2.1")
    )));
}

#[tokio::test]
async fn assistant_address_group_choice_proposals_callbacks_and_funnel_events() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, handle, assistant) = new_runtime();
    let ctx = AssistantContext {
        state: &state,
        assistant: &assistant,
        ports: &ports,
        config: &config,
    };

    // 1) Address proposal + asst:addr:private:<token> click + FunnelStage::{ActionsShown, ReplyDelivered, ActionClicked}
    let addr_candidate = AssistantAddressCandidate {
        source_id: "dtek-kyiv".to_string(),
        settlement: String::new(),
        street: "Хрещатик".to_string(),
        building: "1".to_string(),
    };
    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Графік для вул. Хрещатик, 1".to_string(),
        address: Some(addr_candidate.clone()),
        group: None,
        choices: None,
        clear_previous_actions: false,
    });

    assert!(handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(USER_ID, USER_ID, "Хрещатик 1 графік"),
    )
    .await
    .is_ok());

    let (addr_msg_id, addr_cb) = {
        let rt = assistant.borrow();
        let prop = rt.address_proposals.get(&USER_ID).cloned();
        assert!(prop.is_some());
        let p = match prop {
            Some(v) => v,
            None => return,
        };
        (
            p.message_id,
            format!("{ASSISTANT_ADDR_CALLBACK_PREFIX}private:{}", p.token),
        )
    };

    // Verify inline button used `asst:addr:` prefix
    let has_addr_btn = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendInlineKeyboard { rows, .. }
                if rows.iter().flatten().any(|b| matches!(b, InlineButton::Callback { data, .. } if data == &addr_cb))
        )
    });
    assert!(has_addr_btn);

    for (chat_id, user_id, msg_id) in [
        (ADMIN_ID, ADMIN_ID, addr_msg_id),
        (USER_ID, ADMIN_ID, addr_msg_id),
        (USER_ID, USER_ID, addr_msg_id + 1),
    ] {
        let outcome = try_handle_assistant_callback(
            ctx,
            AssistantCallbackRequest {
                chat_id,
                user_id,
                chat_type: Some("private"),
                callback_message_id: msg_id,
                callback_id: "cb-wrong-context",
                callback_data: Some(&addr_cb),
            },
        )
        .await;
        assert!(matches!(outcome, Ok(AssistantCallbackOutcome::Handled)));
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        assert!(assistant.borrow().address_proposals.contains_key(&USER_ID));
    }

    let cb_outcome = try_handle_assistant_callback(
        ctx,
        AssistantCallbackRequest {
            chat_id: USER_ID,
            chat_type: Some("private"),
            user_id: USER_ID,
            callback_message_id: addr_msg_id,
            callback_id: "cb-addr",
            callback_data: Some(&addr_cb),
        },
    )
    .await;
    assert!(matches!(
        cb_outcome,
        Ok(AssistantCallbackOutcome::StartAddressConfirmation { .. })
    ));

    // Pre-filled setup session stored in BotRuntimeState
    let session = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&USER_ID.to_string())
        .cloned();
    assert!(session.is_some());
    if let Some(s) = session {
        assert_eq!(s.step, SetupStep::AwaitAddressConfirmation);
        assert_eq!(s.region_id.as_deref(), Some("kyiv"));
        assert_eq!(s.street.as_deref(), Some("Хрещатик"));
        assert_eq!(s.house.as_deref(), Some("1"));
        assert_eq!(s.assistant_address_target, "private");
        assert!(s.assistant_funnel_id.is_some());
        assert!(s.setup_wizard_message_id.is_some());
        assert_ne!(s.setup_wizard_message_id, Some(addr_msg_id));
    }
    let has_confirm_ok = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::SendInlineKeyboard { rows, .. }
                if rows.iter().flatten().any(|b| matches!(b, InlineButton::Callback { data, .. } if data == "setup:confirm:ok"))
        )
    });
    assert!(
        has_confirm_ok,
        "address confirmation keyboard must emit setup:confirm:ok"
    );

    // Second click on consumed token is rejected as stale
    let stale_res = try_handle_assistant_callback(
        ctx,
        AssistantCallbackRequest {
            chat_id: USER_ID,
            chat_type: Some("private"),
            user_id: USER_ID,
            callback_message_id: addr_msg_id,
            callback_id: "cb-addr-stale",
            callback_data: Some(&addr_cb),
        },
    )
    .await;
    assert!(matches!(stale_res, Ok(AssistantCallbackOutcome::Handled)));

    // Verify funnel stages ActionsShown, ReplyDelivered, ActionClicked were logged
    {
        let stages: Vec<FunnelStage> = harness
            .assistant
            .funnel_events
            .lock()
            .iter()
            .map(|(s, _, _)| *s)
            .collect();
        assert!(stages.contains(&FunnelStage::ActionsShown));
        assert!(stages.contains(&FunnelStage::ReplyDelivered));
        assert!(stages.contains(&FunnelStage::ActionClicked));
    }

    // Clear setup session so we can test group proposal
    state.borrow_mut().persistent.setup_sessions.clear();

    // 2) Group proposal + asst:grp:channel:<token> click
    harness.collector.snapshots.lock().insert(
        "kyiv".into(),
        dtek_core::models::DtekRegionSnapshot {
            success: true,
            schedule_json: serde_json::json!({"fact": setup_tests::kyiv_fact()}).to_string(),
            ..Default::default()
        },
    );
    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Графік для Групи 3.2".to_string(),
        address: None,
        group: Some(AssistantGroupCandidate {
            source_id: "dtek-kyiv".to_string(),
            group: "GPV3.2".to_string(),
        }),
        choices: None,
        clear_previous_actions: false,
    });
    assert!(handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(USER_ID, USER_ID, "Група 3.2 Київ"),
    )
    .await
    .is_ok());

    let (grp_msg_id, grp_cb) = {
        let rt = assistant.borrow();
        let Some(p) = rt.group_proposals.get(&USER_ID) else {
            panic_free_fail("expected group proposal");
            return;
        };
        (
            p.message_id,
            format!("{ASSISTANT_GRP_CALLBACK_PREFIX}channel:{}", p.token),
        )
    };

    let grp_outcome = try_handle_assistant_callback(
        ctx,
        AssistantCallbackRequest {
            chat_id: USER_ID,
            chat_type: Some("private"),
            user_id: USER_ID,
            callback_message_id: grp_msg_id,
            callback_id: "cb-grp",
            callback_data: Some(&grp_cb),
        },
    )
    .await;
    assert!(matches!(
        grp_outcome,
        Ok(AssistantCallbackOutcome::StartGroupConfirmation { .. })
    ));

    state.borrow_mut().persistent.setup_sessions.clear();

    // 3) Choice disambiguation + asst:choice:<token>:0 click
    let long_label =
        "Київська область, Броварський район, дуже довга вулиця Незалежності, буд. 118Б";
    assert!(shorten_assistant_choice_label(long_label).chars().count() <= 60);

    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Оберіть адресу".to_string(),
        address: None,
        group: None,
        choices: Some(AssistantAddressChoices {
            prompt: "Знайдено кілька варіантів:".to_string(),
            options: vec![AssistantAddressChoice {
                address: Some(addr_candidate.clone()),
                label: "Київ, Хрещатик, 1".to_string(),
                follow_up: None,
            }],
        }),
        clear_previous_actions: false,
    });
    assert!(handle_assistant_command(
        ctx,
        AssistantCommandInput::simple(USER_ID, USER_ID, "Хрещатик"),
    )
    .await
    .is_ok());

    let (choice_msg_id, choice_cb) = {
        let rt = assistant.borrow();
        let Some(p) = rt.choice_proposals.get(&USER_ID) else {
            panic_free_fail("expected choice proposal");
            return;
        };
        (
            p.message_id,
            format!("{ASSISTANT_CHOICE_CALLBACK_PREFIX}{}:0", p.token),
        )
    };

    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: String::new(),
        address: None,
        group: None,
        choices: None,
        clear_previous_actions: false,
    });
    let failed = try_handle_assistant_callback(
        ctx,
        AssistantCallbackRequest {
            chat_id: USER_ID,
            chat_type: Some("private"),
            user_id: USER_ID,
            callback_message_id: choice_msg_id,
            callback_id: "cb-temporary-error",
            callback_data: Some(&choice_cb),
        },
    )
    .await;
    assert!(matches!(failed, Ok(AssistantCallbackOutcome::Handled)));
    assert!(assistant.borrow().choice_proposals.contains_key(&USER_ID));
    assert!(!harness.telegram.recorded_calls().iter().any(|call| matches!(
        call, RecordedTelegramCall::RemoveInlineKeyboard { message_id, .. }
            if *message_id == choice_msg_id
    )));

    *harness.assistant.next_reply.lock() = Some(AssistantAddressReply {
        text: "Ось графік для Хрещатик 1".to_string(),
        address: Some(addr_candidate),
        group: None,
        choices: None,
        clear_previous_actions: false,
    });

    let choice_outcome = try_handle_assistant_callback(
        ctx,
        AssistantCallbackRequest {
            chat_id: USER_ID,
            chat_type: Some("private"),
            user_id: USER_ID,
            callback_message_id: choice_msg_id,
            callback_id: "cb-choice",
            callback_data: Some(&choice_cb),
        },
    )
    .await;
    assert!(matches!(
        choice_outcome,
        Ok(AssistantCallbackOutcome::Handled)
    ));

    // Inline keyboard retired on original choice message
    let removed_kb = harness.telegram.recorded_calls().iter().any(|c| {
        matches!(
            c,
            RecordedTelegramCall::RemoveInlineKeyboard { message_id, .. }
                if *message_id == choice_msg_id
        )
    });
    assert!(removed_kb);

    // 4) FirstDelivery funnel CAS is idempotent
    let sub = ChannelSubscriptionState {
        subscription_id: "SFUNNEL1".to_string(),
        owner_user_id: USER_ID,
        channel_chat_id: USER_ID.to_string(),
        assistant_funnel_id: Some("funnel-xyz".to_string()),
        assistant_first_delivery_at_utc: None,
        ..ChannelSubscriptionState::default()
    };
    let first =
        try_record_assistant_first_delivery(&ports, &config, &handle, &sub, Utc::now()).await;
    assert!(matches!(first, Ok(true)));
    let second =
        try_record_assistant_first_delivery(&ports, &config, &handle, &sub, Utc::now()).await;
    assert!(matches!(second, Ok(false)));
    assert!(harness
        .assistant
        .funnel_events
        .lock()
        .iter()
        .any(|(stage, _, fid)| *stage == FunnelStage::FirstDelivery && fid == "funnel-xyz"));
}

#[tokio::test]
async fn local_help_links_to_schedules_and_keeps_address_deletion_separate() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut config = test_config();
    config.data_api.enabled = true;
    config.data_api.base_url = "https://example.invalid".into();
    config.data_api.service_token = "test".into();
    let (state, _handle, assistant) = new_runtime();
    for (id, owner, question, expected) in [
        (
            "other",
            ADMIN_ID,
            "Що робити далі?",
            vec![
                ("➕ Додати адресу", "manage:add:0"),
                ("🔢 Знаю свою групу", "manage:known_group:0"),
            ],
        ),
        (
            "one",
            USER_ID,
            "Як користуватися ботом?",
            vec![
                ("📅 Мій графік", "manage:schedules:0"),
                ("➕ Додати графік", "manage:new:0"),
            ],
        ),
        (
            "one",
            USER_ID,
            "Як вимкнути сповіщення?",
            vec![("⚙️ Налаштувати", "manage:open:one|0")],
        ),
        (
            "two",
            USER_ID,
            "Як увімкнути сповіщення?",
            vec![("📅 Мої графіки", "manage:schedules:0")],
        ),
        (
            "two",
            USER_ID,
            "Як додати канал?",
            vec![("➕ Додати графік", "manage:new:0")],
        ),
        (
            "two",
            USER_ID,
            "Як видалити адресу?",
            vec![("📍 Збережені адреси", "shared:list:0")],
        ),
    ] {
        state.borrow_mut().persistent.subscriptions.insert(
            id.into(),
            ChannelSubscriptionState {
                owner_user_id: owner,
                subscription_id: id.into(),
                channel_chat_id: owner.to_string(),
                enabled: true,
                ..ChannelSubscriptionState::default()
            },
        );
        let outcome = try_handle_local_assistant_help(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, question,
        )
        .await;
        assert!(matches!(outcome, Ok(true)), "{question}");
        let calls = harness.telegram.recorded_calls();
        let actions = calls
            .last()
            .into_iter()
            .filter_map(|call| match call {
                RecordedTelegramCall::SendInlineKeyboard { rows, .. } => Some(rows),
                _ => None,
            })
            .flatten()
            .flatten()
            .filter_map(|button| match button {
                InlineButton::Callback { text, data } if data != "manage:menu:0" => {
                    Some((text.as_str(), data.as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(actions, expected, "{question}");
    }
}

#[tokio::test]
async fn settings_help_matches_current_controls_and_never_modifies_the_schedule() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let mut config = test_config();
    config.bot.open_ai_enabled = false;
    config.bot.setup_web_app_enabled = true;
    config.bot.setup_web_app_url = "https://example.invalid".into();
    let (state, _handle, assistant) = new_runtime();
    state.borrow_mut().persistent.subscriptions.insert(
        "own".into(),
        ChannelSubscriptionState {
            owner_user_id: USER_ID,
            subscription_id: "own".into(),
            channel_chat_id: USER_ID.to_string(),
            enabled: true,
            notify_on_schedule_changes: false,
            ..Default::default()
        },
    );
    for (question, expected) in [
        ("Як налаштувати тихі години?", "весь чат"),
        ("Як увімкнути сповіщення?", "Оновлені графіки надходитимуть"),
        ("Як видалити адресу?", "🗑 Припинити надсилання"),
    ] {
        let result = try_handle_local_assistant_help(
            &state, &assistant, &ports, &config, USER_ID, USER_ID, question,
        )
        .await;
        assert!(matches!(result, Ok(true)), "{question}");
        assert!(matches!(
            harness.telegram.recorded_calls().last(),
            Some(RecordedTelegramCall::SendInlineKeyboard { chat_id: USER_ID, text, .. })
                if text.contains(expected)
        ), "{question}");
    }
    let snapshot = state.borrow();
    let subscription = &snapshot.persistent.subscriptions["own"];
    assert!(subscription.enabled && !subscription.notify_on_schedule_changes);
}

#[tokio::test]
async fn local_help_and_mid_setup_help_preserve_setup_session() {
    assert_eq!(
        classify_local_assistant_help("Як видалити адресу?"),
        Some(LocalAssistantHelpKind::DeleteAddress)
    );
    assert_eq!(
        classify_local_assistant_help("Підкажіть як додати канал"),
        Some(LocalAssistantHelpKind::Channel)
    );
    assert_eq!(
        classify_local_assistant_help("світло вже є"),
        Some(LocalAssistantHelpKind::PowerObservation)
    );
    assert_eq!(
        classify_local_assistant_help("???"),
        Some(LocalAssistantHelpKind::Clarify)
    );
    assert_eq!(classify_local_assistant_help("Хрещатик 12"), None);

    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();

    // Outside setup: local help responds deterministically
    let local_ok = try_handle_local_assistant_help(
        &state,
        &assistant,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        "Як видалити мою адресу?",
    )
    .await;
    assert!(matches!(local_ok, Ok(true)));

    // Mid-setup: try_handle_setup_help answers question WITHOUT destroying active SetupSessionState
    state.borrow_mut().upsert_setup_session(SetupSessionState {
        user_id: USER_ID,
        chat_id: USER_ID,
        step: SetupStep::AwaitHouse,
        region_id: Some("kyiv".to_string()),
        street: Some("Хрещатик".to_string()),
        assistant_funnel_id: Some("funnel-setup".to_string()),
        ..SetupSessionState::default()
    });

    let setup_help =
        try_handle_setup_help(&state, &ports, &config, USER_ID, "що робити далі?").await;
    assert!(matches!(setup_help, Ok(true)));

    // Session MUST still exist and remain at AwaitHouse!
    let still_active = state
        .borrow()
        .persistent
        .setup_sessions
        .get(&USER_ID.to_string())
        .cloned();
    assert!(still_active.is_some());
    if let Some(s) = still_active {
        assert_eq!(s.step, SetupStep::AwaitHouse);
        assert_eq!(s.street.as_deref(), Some("Хрещатик"));
    }

    // Normal house input is NOT hijacked by setup help
    let not_help = try_handle_setup_help(&state, &ports, &config, USER_ID, "12А").await;
    assert!(matches!(not_help, Ok(false)));
}

#[tokio::test]
async fn intent_routing_and_address_wizard_parsing_and_free_text_dispatch() {
    // Intent routing JSON parser checks
    let parsed = try_parse_intent_routing_result(
        "```json\n{\"command\":\"manage\",\"args\":\"\",\"reason\":\"open list\",\"confidence\":\"high\"}\n```",
    );
    assert!(matches!(
        parsed,
        Some(ref r) if r.command == "/manage" && r.confidence.as_deref() == Some("high")
    ));
    assert!(try_parse_intent_routing_result("{\"command\":\"/drop_db\",\"args\":\"\"}").is_none());
    assert!(try_parse_intent_routing_result("not json").is_none());
    for command in [
        "/schedule",
        "/add",
        "/setup",
        "/group",
        "/manage",
        "/settings",
    ] {
        let json = serde_json::json!({ "command": command });
        let parsed = try_parse_intent_routing_result(&json.to_string());
        assert!(matches!(parsed, Some(route) if route.command == command));
        assert!(super::intent::build_intent_routing_system_prompt().contains(command));
    }

    // Address wizard JSON parser & component normalizers
    let wiz = try_parse_address_wizard_result(
        "{\"isAddressRequest\":true,\"regionId\":\"kyiv_obl\",\"city\":\"м. Бровари\",\"street\":\"вул. Незалежності\",\"house\":\"буд. 12А кв. 45\",\"confidence\":\"high\"}",
    );
    assert!(wiz.is_some());
    if let Some(w) = wiz {
        assert!(w.is_address_request);
        assert_eq!(normalize_address_wizard_city(&w.city), "Бровари");
        assert_eq!(normalize_address_wizard_street(&w.street), "Незалежності");
        assert_eq!(normalize_address_wizard_house(&w.house), "12А");
    }

    assert!(looks_like_standalone_address_candidate(
        "Київ вул. Хрещатик 12А"
    ));
    assert!(!looks_like_standalone_address_candidate(
        "Коли буде світло на Хрещатик 12?"
    ));

    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let (state, _handle, assistant) = new_runtime();

    // Intent routing for admin maps free text to /status
    *harness.assistant.next_intent_json.lock() =
        Some("{\"command\":\"/status\",\"args\":\"\",\"reason\":\"check status\"}".to_string());
    let routed = try_handle_intent_routing(
        &state,
        &ports,
        &config,
        ADMIN_ID,
        ADMIN_ID,
        "Покажи статус моїх підписок",
    )
    .await;
    assert!(matches!(routed, Ok(Some(ref r)) if r.command == "/status"));

    // Non-admin does not invoke admin-gated intent routing
    let non_admin_route = try_handle_intent_routing(
        &state,
        &ports,
        &config,
        USER_ID,
        USER_ID,
        "Покажи статус моїх підписок",
    )
    .await;
    assert!(matches!(non_admin_route, Ok(None)));

    // Free-text dispatch routes admin standalone address to StartAddressWizard
    let standalone = try_handle_assistant_free_text(
        &state,
        &assistant,
        &ports,
        &config,
        ADMIN_ID,
        ADMIN_ID,
        "Київ вул. Хрещатик 12А",
    )
    .await;
    assert!(matches!(
        standalone,
        Ok(FreeTextRoutingOutcome::StartAddressWizard { .. })
    ));

    // Free-text dispatch routes admin question through intent router to RoutedCommand
    let free_routed = try_handle_assistant_free_text(
        &state,
        &assistant,
        &ports,
        &config,
        ADMIN_ID,
        ADMIN_ID,
        "Покажи будь ласка статус",
    )
    .await;
    assert!(matches!(
        free_routed,
        Ok(FreeTextRoutingOutcome::RoutedCommand { command, .. }) if command == "/status"
    ));

    // Address wizard during setup extracts normalized steps
    *harness.assistant.next_wizard_json.lock() = Some(
        "{\"isAddressRequest\":true,\"regionId\":\"kyiv_obl\",\"city\":\"м. Бровари\",\"street\":\"вул. Незалежності\",\"house\":\"буд. 14\",\"confidence\":\"high\"}".to_string(),
    );
    let session = SetupSessionState {
        user_id: ADMIN_ID,
        chat_id: ADMIN_ID,
        step: SetupStep::AwaitRegion,
        ..SetupSessionState::default()
    };
    let steps =
        try_handle_address_wizard(&ports, &config, &session, "Бровари вул. Незалежності 14").await;
    assert!(matches!(
        steps,
        Ok(Some(ref s))
            if s.region.as_deref() == Some("kyiv_obl")
                && s.city.as_deref() == Some("Бровари")
                && s.street.as_deref() == Some("Незалежності")
                && s.house.as_deref() == Some("14")
    ));

    // Leave assistant mode clears proposals & flag cleanly
    state.borrow_mut().set_assistant_mode_enabled(USER_ID, true);
    let left = leave_assistant_mode_for_navigation(&state, &assistant, &ports, USER_ID).await;
    assert!(matches!(left, Ok(true)));
    assert!(!state.borrow().is_assistant_mode_enabled(USER_ID));
}

#[tokio::test]
async fn assistant_typing_guard_sends_typing_and_stops_cleanly() {
    let harness = MockBotHarness::new();
    let ports = harness.ports();
    let config = test_config();
    let parent = CancellationToken::new();

    let guard = start_assistant_typing_with_interval(
        Arc::clone(&ports.telegram),
        config.bot.bot_token.clone(),
        USER_ID,
        parent,
        Duration::from_millis(15),
    );
    let count_typing = || {
        harness
            .telegram
            .recorded_calls()
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    RecordedTelegramCall::SendChatAction { chat_id, action }
                        if *chat_id == USER_ID && action == "typing"
                )
            })
            .count()
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while count_typing() == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    guard.stop().await;

    let typing_count = count_typing();
    assert!(typing_count >= 1);

    // Ensure no further typing actions fire after stop().
    tokio::time::sleep(Duration::from_millis(35)).await;
    let typing_after = count_typing();
    assert_eq!(typing_after, typing_count);
}

fn panic_free_fail(msg: &str) {
    assert_eq!("", msg);
}

#[tokio::test]
async fn first_voice_enters_assistant_and_reuses_the_same_recording() {
    let h = MockBotHarness::new();
    let ports = h.ports();
    let cfg = test_config();
    let (state, _handle, assistant) = new_runtime();
    let ctx = AssistantContext {
        state: &state,
        assistant: &assistant,
        ports: &ports,
        config: &cfg,
    };
    let voice = dtek_core::models::TelegramVoiceDto {
        file_id: "voice".into(),
        duration: 5,
        file_size: None,
    };
    *h.assistant.transcript.lock() = Some("Де графік для Ліхтарної 27?".into());
    super::mode::handle_voice(ctx, USER_ID, &voice)
        .await
        .unwrap();
    assert!(state.borrow().is_assistant_mode_enabled(USER_ID));
    assert_eq!(*h.assistant.voice_requests.lock(), 1);
    let calls = h.telegram.recorded_calls();
    assert!(calls.iter().any(|call| matches!(call,
        RecordedTelegramCall::SendReplyKeyboard { text, buttons, .. }
        if text == "🎙 Розпізнаю голосове…" && buttons.iter().any(|b| b == ASSISTANT_EXIT_BUTTON))));
    assert!(calls.iter().any(|call| matches!(call,
        RecordedTelegramCall::SendText{text,..} | RecordedTelegramCall::SendReplyKeyboard{text,..}
        | RecordedTelegramCall::SendInlineKeyboard{text,..} if text.contains("Ліхтарної 27"))));

    *h.assistant.transcript.lock() = Some("/broadcast".into());
    super::mode::handle_voice(ctx, USER_ID, &voice)
        .await
        .unwrap();
    assert_eq!(*h.assistant.voice_requests.lock(), 2);
    let calls = h.telegram.recorded_calls();
    assert_eq!(
        calls
            .iter()
            .filter(
                |call| matches!(call, RecordedTelegramCall::SendReplyKeyboard{text,..}
        if text.contains("Розпізнаю"))
            )
            .count(),
        1
    );
    assert!(calls.iter().any(
        |call| matches!(call, RecordedTelegramCall::SendText{text,..}
        if text.contains("Не вдалося розпізнати"))
    ));
}

#[tokio::test]
async fn invalid_voice_or_failed_keyboard_preserves_setup_and_skips_transcription() {
    let h = MockBotHarness::new();
    let ports = h.ports();
    let cfg = test_config();
    let (state, _handle, assistant) = new_runtime();
    state.borrow_mut().upsert_setup_session(SetupSessionState {
        user_id: USER_ID,
        chat_id: USER_ID,
        step: SetupStep::AwaitStreet,
        ..Default::default()
    });
    let ctx = AssistantContext {
        state: &state,
        assistant: &assistant,
        ports: &ports,
        config: &cfg,
    };
    let mut voice = dtek_core::models::TelegramVoiceDto {
        file_id: "voice".into(),
        duration: 5,
        file_size: None,
    };
    super::mode::handle_voice(ctx, USER_ID, &voice)
        .await
        .unwrap();
    *h.assistant.transcript.lock() = Some("Графік на завтра".into());
    voice.duration = 61;
    super::mode::handle_voice(ctx, USER_ID, &voice)
        .await
        .unwrap();
    voice.duration = 5;
    voice.file_size = Some(2 * 1024 * 1024 + 1);
    super::mode::handle_voice(ctx, USER_ID, &voice)
        .await
        .unwrap();
    voice.file_size = None;
    h.telegram.fail_chats_403.lock().push(USER_ID.to_string());
    super::mode::handle_voice(ctx, USER_ID, &voice)
        .await
        .unwrap();
    assert!(!state.borrow().is_assistant_mode_enabled(USER_ID));
    assert!(state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&USER_ID.to_string()));
    assert_eq!(*h.assistant.voice_requests.lock(), 0);
}

#[tokio::test]
async fn manual_assistant_intro_explains_voice_without_provider_names() {
    let h = MockBotHarness::new();
    let ports = h.ports();
    let cfg = test_config();
    let (state, _handle, _assistant) = new_runtime();
    *h.assistant.transcript.lock() = Some("Графік".into());
    enter_assistant_mode(&state, &ports, &cfg, USER_ID, USER_ID)
        .await
        .unwrap();
    assert!(h.telegram.recorded_calls().iter().any(|call| matches!(call,
        RecordedTelegramCall::SendReplyKeyboard { text, .. }
        if text.contains("голосове до 60 секунд") && !text.contains("Fish Audio")
            && !text.contains("OpenRouter") && !text.contains("OpenAI"))));
}
