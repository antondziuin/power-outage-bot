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
