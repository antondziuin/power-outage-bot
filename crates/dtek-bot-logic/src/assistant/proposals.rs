//! Per-user pending assistant address, group, and choice proposals, inline action buttons
//! (`asst:addr:*`, `asst:grp:*`, `asst:choice:*` plus legacy `assistant_*:` aliases),
//! funnel stage telemetry (`ReplyDelivered`, `ActionsShown`, `ActionClicked`, `FirstDelivery`),
//! and click callback handlers opening pre-filled setup sessions.
//!
//! Ported from `AssistantAddresses.cs`, `AssistantGroups.cs`, `AssistantChoices.cs`,
//! and `AssistantFunnel.cs`.

use std::cell::RefCell;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use uuid::Uuid;

use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressChoice, AssistantAddressChoices,
    AssistantAddressReply, AssistantGroupCandidate, ChannelSubscriptionState,
    DtekDataApiSubscription, SetupSessionState, SetupStep,
};
use dtek_core::regions::source_id_for_region;

use crate::assistant::{
    answer_callback_safe,
    mode::{handle_assistant_command, leave_assistant_mode_for_navigation},
    send_private_text_safe, AssistantRuntime,
};
use crate::error::BotResult;
use crate::fingerprints::data_api_settlement;
use crate::outage_text::{build_address_label, build_manual_group_label};
use crate::parsing::{sanitize_for_telegram_html, try_normalize_manual_group_key};
use crate::ports::{BotPorts, BotRuntimeConfig, FunnelStage, InlineButton, SendLane};
use crate::state::{StateCommand, StateHandle};

pub const ASSISTANT_ADDR_CALLBACK_PREFIX: &str = "asst:addr:";
pub const ASSISTANT_GRP_CALLBACK_PREFIX: &str = "asst:grp:";
pub const ASSISTANT_CHOICE_CALLBACK_PREFIX: &str = "asst:choice:";

pub const LEGACY_ASSISTANT_ADDR_CALLBACK_PREFIX: &str = "assistant_address:";
pub const LEGACY_ASSISTANT_GRP_CALLBACK_PREFIX: &str = "assistant_group:";
pub const LEGACY_ASSISTANT_CHOICE_CALLBACK_PREFIX: &str = "assistant_choice:";

pub const PROPOSAL_LIFETIME_SECS: i64 = 15 * 60;
pub const ASSISTANT_CHOICE_BUTTON_MAX_LEN: usize = 60;

/// Pending per-user address proposal shown beneath an assistant reply.
#[derive(Debug, Clone)]
pub struct AssistantAddressProposal {
    pub token: String,
    pub chat_id: i64,
    pub message_id: i32,
    pub address: AssistantAddressCandidate,
    pub expires_at_utc: DateTime<Utc>,
    pub funnel_id: String,
}

/// Pending per-user group-only proposal shown beneath an assistant reply.
#[derive(Debug, Clone)]
pub struct AssistantGroupProposal {
    pub token: String,
    pub chat_id: i64,
    pub message_id: i32,
    pub group: AssistantGroupCandidate,
    pub expires_at_utc: DateTime<Utc>,
    pub funnel_id: String,
}

/// Pending per-user numbered disambiguation choices shown beneath an assistant reply.
#[derive(Debug, Clone)]
pub struct AssistantChoiceProposal {
    pub token: String,
    pub chat_id: i64,
    pub message_id: i32,
    pub choices: Vec<AssistantAddressChoice>,
    pub expires_at_utc: DateTime<Utc>,
}

/// Result of handling an assistant inline callback (`asst:addr:*`, `asst:grp:*`, `asst:choice:*`).
#[derive(Debug, Clone)]
pub enum AssistantCallbackOutcome {
    /// Callback data did not match any assistant proposal prefix.
    NotMatched,
    /// Callback was handled (stale/rejected/paused/limit-reached or choice re-queried).
    Handled,
    /// Pre-filled address confirmation `SetupSessionState` was saved and confirmation card sent.
    StartAddressConfirmation { session: SetupSessionState },
    /// Pre-filled group-only confirmation `SetupSessionState` was saved and confirmation card sent.
    StartGroupConfirmation { session: SetupSessionState },
    /// User already owns this address in Data API, and it is paused/inactive.
    OwnedAddressPaused {
        address: DtekDataApiSubscription,
        notice: String,
    },
}

/// Validates and maps an assistant address candidate to a configured region ID.
#[must_use]
pub fn resolve_assistant_address_region(
    address: &AssistantAddressCandidate,
    config: &BotRuntimeConfig,
) -> Option<String> {
    if address.building.trim().is_empty() {
        return None;
    }
    let fields = [
        address.source_id.as_str(),
        address.settlement.as_str(),
        address.street.as_str(),
        address.building.as_str(),
    ];
    if fields
        .iter()
        .any(|v| v.len() > 512 || v.chars().any(char::is_control))
    {
        return None;
    }

    config
        .bot
        .region_sources
        .keys()
        .find(|region| {
            source_id_for_region(region) == Some(address.source_id.as_str())
                && data_api_settlement(region, &address.settlement) == address.settlement
                && (!config.requires_city(region) || !address.settlement.trim().is_empty())
                && (!address.street.trim().is_empty() || config.requires_city(region))
        })
        .cloned()
}

/// Validates and maps an assistant group candidate to a configured region ID.
#[must_use]
pub fn resolve_assistant_group_region(
    group: &AssistantGroupCandidate,
    config: &BotRuntimeConfig,
) -> Option<String> {
    if group.source_id.trim().is_empty()
        || group.source_id.len() > 128
        || group.source_id.chars().any(char::is_control)
        || group.group.trim().is_empty()
        || group.group.len() > 128
        || group.group.chars().any(char::is_control)
    {
        return None;
    }
    let normalized = try_normalize_manual_group_key(&group.group)?;
    if group.group != normalized {
        return None;
    }

    config
        .bot
        .region_sources
        .iter()
        .find(|(region, source_url)| {
            !source_url.trim().is_empty()
                && source_id_for_region(region) == Some(group.source_id.as_str())
        })
        .map(|(region, _)| region.clone())
}

/// Shortens an assistant choice button label to `<= 60` Unicode scalars, preserving both start and end.
#[must_use]
pub fn shorten_assistant_choice_label(label: &str) -> String {
    let chars: Vec<char> = label.chars().collect();
    if chars.len() <= ASSISTANT_CHOICE_BUTTON_MAX_LEN {
        return label.to_string();
    }
    let head = (ASSISTANT_CHOICE_BUTTON_MAX_LEN - 1) / 2;
    let tail = ASSISTANT_CHOICE_BUTTON_MAX_LEN - 1 - head;
    let left: String = chars.iter().take(head).collect();
    let right: String = chars
        .iter()
        .skip(chars.len().saturating_sub(tail))
        .collect();
    format!("{}…{}", left.trim_end(), right.trim_start())
}

/// Delivers an assistant reply with optional address/group/choice inline action buttons
/// and logs `FunnelStage::ReplyDelivered` (+ `FunnelStage::ActionsShown` when buttons attach).
pub async fn deliver_assistant_reply(
    ctx: crate::assistant::AssistantContext<'_>,
    chat_id: i64,
    user_id: i64,
    reply_text: &str,
    reply: &AssistantAddressReply,
    choices: Option<&AssistantAddressChoices>,
) -> BotResult<bool> {
    let assistant = ctx.assistant;
    let ports = ctx.ports;
    let config = ctx.config;
    if reply.clear_previous_actions {
        assistant.borrow_mut().clear_proposals(user_id);
    }

    let (delivered, funnel_id, action_kind) = if let Some(ref addr) = reply.address {
        let (ok, fid) = send_assistant_address_reply(
            assistant, ports, config, chat_id, user_id, reply_text, addr,
        )
        .await?;
        (ok, fid, Some("address"))
    } else if let Some(ch) = choices {
        let ok =
            send_assistant_choice_reply(assistant, ports, config, chat_id, user_id, reply_text, ch)
                .await?;
        (ok, Uuid::new_v4().to_string(), Some("choice"))
    } else if let Some(ref grp) = reply.group {
        let (ok, fid) =
            send_assistant_group_reply(assistant, ports, config, chat_id, user_id, reply_text, grp)
                .await?;
        (ok, fid, Some("group"))
    } else {
        let ok = send_private_text_safe(ports, config, chat_id, reply_text)
            .await?
            .success;
        (ok, Uuid::new_v4().to_string(), None)
    };

    ports.assistant.log_funnel_event(
        FunnelStage::ReplyDelivered,
        user_id,
        chat_id,
        &funnel_id,
        action_kind,
        None,
        delivered,
    );

    Ok(delivered)
}

async fn send_assistant_address_reply(
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    text: &str,
    address: &AssistantAddressCandidate,
) -> BotResult<(bool, String)> {
    let now = Utc::now();
    assistant.borrow_mut().prune_expired_proposals(now);

    if chat_id != user_id
        || user_id <= 0
        || resolve_assistant_address_region(address, config).is_none()
    {
        let ok = send_private_text_safe(ports, config, chat_id, text)
            .await?
            .success;
        return Ok((ok, Uuid::new_v4().to_string()));
    }

    let funnel_id = {
        let mut rt = assistant.borrow_mut();
        let existing_funnel = rt
            .address_proposals
            .get(&user_id)
            .filter(|p| &p.address == address)
            .map(|p| p.funnel_id.clone());
        rt.clear_proposals(user_id);
        existing_funnel.unwrap_or_else(|| Uuid::new_v4().to_string())
    };

    let token = generate_proposal_token();
    let rows = vec![
        vec![InlineButton::callback(
            "🔔 Повідомляти тут",
            format!("{ASSISTANT_ADDR_CALLBACK_PREFIX}private:{token}"),
        )],
        vec![InlineButton::callback(
            "📣 Додати у групу/канал",
            format!("{ASSISTANT_ADDR_CALLBACK_PREFIX}channel:{token}"),
        )],
    ];

    let res = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            &rows,
            SendLane::Interactive,
        )
        .await?;

    if res.success {
        if let Some(mid) = res.message_id.filter(|&id| id > 0) {
            assistant.borrow_mut().address_proposals.insert(
                user_id,
                AssistantAddressProposal {
                    token,
                    chat_id,
                    message_id: mid,
                    address: address.clone(),
                    expires_at_utc: Utc::now() + Duration::seconds(PROPOSAL_LIFETIME_SECS),
                    funnel_id: funnel_id.clone(),
                },
            );
            ports.assistant.log_funnel_event(
                FunnelStage::ActionsShown,
                user_id,
                chat_id,
                &funnel_id,
                Some("address"),
                None,
                true,
            );
        }
        return Ok((true, funnel_id));
    }

    let fallback = send_private_text_safe(ports, config, chat_id, text)
        .await?
        .success;
    Ok((fallback, funnel_id))
}

async fn send_assistant_group_reply(
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    text: &str,
    group: &AssistantGroupCandidate,
) -> BotResult<(bool, String)> {
    let now = Utc::now();
    assistant.borrow_mut().prune_expired_proposals(now);

    if chat_id != user_id || user_id <= 0 || resolve_assistant_group_region(group, config).is_none()
    {
        let ok = send_private_text_safe(ports, config, chat_id, text)
            .await?
            .success;
        return Ok((ok, Uuid::new_v4().to_string()));
    }

    let funnel_id = {
        let mut rt = assistant.borrow_mut();
        let existing_funnel = rt
            .group_proposals
            .get(&user_id)
            .filter(|p| &p.group == group)
            .map(|p| p.funnel_id.clone());
        rt.clear_proposals(user_id);
        existing_funnel.unwrap_or_else(|| Uuid::new_v4().to_string())
    };

    let token = generate_proposal_token();
    let rows = vec![
        vec![InlineButton::callback(
            "🔔 Повідомляти тут",
            format!("{ASSISTANT_GRP_CALLBACK_PREFIX}private:{token}"),
        )],
        vec![InlineButton::callback(
            "📣 Додати у групу/канал",
            format!("{ASSISTANT_GRP_CALLBACK_PREFIX}channel:{token}"),
        )],
    ];

    let res = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            &rows,
            SendLane::Interactive,
        )
        .await?;

    if res.success {
        if let Some(mid) = res.message_id.filter(|&id| id > 0) {
            assistant.borrow_mut().group_proposals.insert(
                user_id,
                AssistantGroupProposal {
                    token,
                    chat_id,
                    message_id: mid,
                    group: group.clone(),
                    expires_at_utc: Utc::now() + Duration::seconds(PROPOSAL_LIFETIME_SECS),
                    funnel_id: funnel_id.clone(),
                },
            );
            ports.assistant.log_funnel_event(
                FunnelStage::ActionsShown,
                user_id,
                chat_id,
                &funnel_id,
                Some("group"),
                None,
                true,
            );
        }
        return Ok((true, funnel_id));
    }

    let fallback = send_private_text_safe(ports, config, chat_id, text)
        .await?
        .success;
    Ok((fallback, funnel_id))
}

async fn send_assistant_choice_reply(
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    fallback_text: &str,
    choices: &AssistantAddressChoices,
) -> BotResult<bool> {
    let now = Utc::now();
    {
        let mut rt = assistant.borrow_mut();
        rt.prune_expired_proposals(now);
        rt.clear_proposals(user_id);
    }

    if chat_id != user_id
        || user_id <= 0
        || choices.options.is_empty()
        || choices.options.len() > 10
    {
        return Ok(
            send_private_text_safe(ports, config, chat_id, fallback_text)
                .await?
                .success,
        );
    }

    let token = generate_proposal_token();
    let rows: Vec<Vec<InlineButton>> = choices
        .options
        .iter()
        .enumerate()
        .map(|(index, choice)| {
            vec![InlineButton::callback(
                shorten_assistant_choice_label(&choice.label),
                format!("{ASSISTANT_CHOICE_CALLBACK_PREFIX}{token}:{index}"),
            )]
        })
        .collect();

    let prompt_text = if choices.prompt.trim().is_empty() {
        fallback_text
    } else {
        choices.prompt.as_str()
    };

    let res = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            prompt_text,
            &rows,
            SendLane::Interactive,
        )
        .await?;

    if res.success {
        if let Some(mid) = res.message_id.filter(|&id| id > 0) {
            assistant.borrow_mut().choice_proposals.insert(
                user_id,
                AssistantChoiceProposal {
                    token,
                    chat_id,
                    message_id: mid,
                    choices: choices.options.clone(),
                    expires_at_utc: Utc::now() + Duration::seconds(PROPOSAL_LIFETIME_SECS),
                },
            );
        }
        return Ok(true);
    }

    Ok(
        send_private_text_safe(ports, config, chat_id, fallback_text)
            .await?
            .success,
    )
}

/// Unified dispatcher handling `asst:addr:*`, `asst:grp:*`, `asst:choice:*`
/// (and legacy `assistant_address:*`, `assistant_group:*`, `assistant_choice:*`).
pub async fn try_handle_assistant_callback(
    ctx: crate::assistant::AssistantContext<'_>,
    req: crate::assistant::AssistantCallbackRequest<'_>,
) -> BotResult<AssistantCallbackOutcome> {
    let Some(data) = req.callback_data else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };

    if data.starts_with(ASSISTANT_ADDR_CALLBACK_PREFIX)
        || data.starts_with(LEGACY_ASSISTANT_ADDR_CALLBACK_PREFIX)
    {
        return try_handle_assistant_address_callback(ctx, req).await;
    }

    if data.starts_with(ASSISTANT_GRP_CALLBACK_PREFIX)
        || data.starts_with(LEGACY_ASSISTANT_GRP_CALLBACK_PREFIX)
    {
        return try_handle_assistant_group_callback(ctx, req).await;
    }

    if data.starts_with(ASSISTANT_CHOICE_CALLBACK_PREFIX)
        || data.starts_with(LEGACY_ASSISTANT_CHOICE_CALLBACK_PREFIX)
    {
        return try_handle_assistant_choice_callback(ctx, req).await;
    }

    Ok(AssistantCallbackOutcome::NotMatched)
}

/// Handles clicks on `asst:addr:<private|channel>:<token>` (and legacy `assistant_address:*`).
pub async fn try_handle_assistant_address_callback(
    ctx: crate::assistant::AssistantContext<'_>,
    req: crate::assistant::AssistantCallbackRequest<'_>,
) -> BotResult<AssistantCallbackOutcome> {
    let state = ctx.state;
    let assistant = ctx.assistant;
    let ports = ctx.ports;
    let config = ctx.config;
    let crate::assistant::AssistantCallbackRequest {
        chat_id,
        chat_type,
        user_id,
        callback_message_id,
        callback_id,
        callback_data,
    } = req;
    let Some(data) = callback_data else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };
    let rest = data
        .strip_prefix(ASSISTANT_ADDR_CALLBACK_PREFIX)
        .or_else(|| data.strip_prefix(LEGACY_ASSISTANT_ADDR_CALLBACK_PREFIX));
    let Some(rest) = rest else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };

    let Some((target_mode, token)) = rest.split_once(':') else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Ця пропозиція вже неактуальна. Напишіть адресу помічнику у власному приватному чаті."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    };

    let is_private_chat = chat_type.is_some_and(|t| t.eq_ignore_ascii_case("private"));
    let proposal = {
        let rt = assistant.borrow();
        rt.address_proposals.get(&user_id).cloned()
    };

    let valid = user_id > 0
        && is_private_chat
        && chat_id == user_id
        && callback_message_id > 0
        && matches!(target_mode, "private" | "channel")
        && proposal.as_ref().is_some_and(|p| {
            p.chat_id == chat_id
                && p.message_id == callback_message_id
                && p.expires_at_utc > Utc::now()
                && p.token == token
        });

    let Some((proposal, region)) = valid.then_some(proposal).flatten().and_then(|p| {
        let reg = resolve_assistant_address_region(&p.address, config)?;
        Some((p, reg))
    }) else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Ця пропозиція вже неактуальна. Напишіть адресу помічнику у власному приватному чаті."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    };

    let session_key = user_id.to_string();
    if state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&session_key)
    {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Завершіть поточне налаштування або натисніть /cancel, потім знову напишіть адресу помічнику."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    }

    ports.assistant.log_funnel_event(
        FunnelStage::ActionClicked,
        user_id,
        chat_id,
        &proposal.funnel_id,
        Some("address"),
        None,
        true,
    );
    assistant.borrow_mut().clear_proposals(user_id);
    answer_callback_safe(
        ports,
        config,
        callback_id,
        Some("Перевірте адресу та групу."),
    )
    .await;
    let _ = leave_assistant_mode_for_navigation(state, assistant, ports, user_id).await?;

    let mut owned_address: Option<DtekDataApiSubscription> = None;
    if config.data_api_configured() {
        if let Some(ref api) = ports.data_api {
            if let Ok(page) = api.get_subscriptions(user_id, 0, 100).await {
                owned_address = page.subscriptions.into_iter().find(|row| {
                    row.source_id == proposal.address.source_id
                        && row.settlement == proposal.address.settlement
                        && row.street == proposal.address.street
                        && row.building == proposal.address.building
                });
                if owned_address.is_none()
                    && page.user.address_limit > 0
                    && page.total >= page.user.address_limit
                {
                    let msg = format!(
                        "Досягнуто ліміт збережених адрес ({}/{}). Видаліть одну зі старих адрес у «Мої адреси», щоб додати нову.",
                        page.total, page.user.address_limit
                    );
                    let _ = send_private_text_safe(ports, config, chat_id, &msg).await?;
                    return Ok(AssistantCallbackOutcome::Handled);
                }
            }
        }
    }

    if let Some(ref owned) = owned_address {
        if !owned.enabled || !owned.monitoring_active {
            let notice = if !owned.enabled {
                "Сповіщення ще не підключено: адресу призупинено для всіх чатів. Натисніть «Увімкнути адресу», потім знову напишіть її помічнику та оберіть спосіб сповіщень."
            } else {
                "Сповіщення ще не підключено: збір даних цієї адреси призупинено адміністратором. Зверніться до адміністратора; після відновлення збору можна підключити сповіщення."
            };
            return Ok(AssistantCallbackOutcome::OwnedAddressPaused {
                address: owned.clone(),
                notice: notice.to_string(),
            });
        }
    }

    let mut session = SetupSessionState {
        user_id,
        chat_id,
        region_id: Some(region.clone()),
        city: Some(proposal.address.settlement.clone()),
        street: Some(proposal.address.street.clone()),
        house: Some(proposal.address.building.clone()),
        step: SetupStep::AwaitAddressConfirmation,
        use_chat_fallback_mode: true,
        assistant_address_target: target_mode.to_string(),
        assistant_funnel_id: Some(proposal.funnel_id.clone()),
        binding_shared_address_id: owned_address.as_ref().map_or(0, |a| a.id),
        setup_wizard_message_id: Some(proposal.message_id),
        updated_at_utc: Utc::now(),
        ..SetupSessionState::default()
    };

    let session_key = user_id.to_string();
    state.borrow_mut().upsert_setup_session(session.clone());

    let region_label = config.region_display_name(&region);
    let addr_label = build_address_label(
        &region_label,
        &proposal.address.settlement,
        &proposal.address.street,
        &proposal.address.building,
    );
    let confirm_text = format!(
        "Перевірте адресу:\n🏠 {}\n\nПідтвердити цю адресу?",
        sanitize_for_telegram_html(&addr_label)
    );
    let rows = vec![
        vec![InlineButton::callback(
            "✅ Підтвердити адресу",
            "setup:confirm:ok",
        )],
        vec![InlineButton::callback("❌ Скасувати", "setup:cancel:1")],
    ];
    let rendered = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            &confirm_text,
            &rows,
            SendLane::Interactive,
        )
        .await?;

    if !rendered.success {
        {
            let mut st = state.borrow_mut();
            st.persistent.setup_sessions.remove(&session_key);
            st.state_dirty = true;
        }
        let _ = send_private_text_safe(
            ports,
            config,
            chat_id,
            "Не вдалося відкрити підтвердження адреси. Запитайте адресу помічника ще раз.",
        )
        .await?;
        return Ok(AssistantCallbackOutcome::Handled);
    }

    if let Some(new_mid) = rendered.message_id.filter(|&id| id > 0) {
        session.setup_wizard_message_id = Some(new_mid);
        session.house_keyboard_message_id = None;
        let mut st = state.borrow_mut();
        if let Some(live) = st.persistent.setup_sessions.get_mut(&session_key) {
            live.setup_wizard_message_id = Some(new_mid);
            live.house_keyboard_message_id = None;
            st.state_dirty = true;
        }
    }

    Ok(AssistantCallbackOutcome::StartAddressConfirmation { session })
}

/// Handles clicks on `asst:grp:<private|channel>:<token>` (and legacy `assistant_group:*`).
pub async fn try_handle_assistant_group_callback(
    ctx: crate::assistant::AssistantContext<'_>,
    req: crate::assistant::AssistantCallbackRequest<'_>,
) -> BotResult<AssistantCallbackOutcome> {
    let state = ctx.state;
    let assistant = ctx.assistant;
    let ports = ctx.ports;
    let config = ctx.config;
    let crate::assistant::AssistantCallbackRequest {
        chat_id,
        chat_type,
        user_id,
        callback_message_id,
        callback_id,
        callback_data,
    } = req;
    let Some(data) = callback_data else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };
    let rest = data
        .strip_prefix(ASSISTANT_GRP_CALLBACK_PREFIX)
        .or_else(|| data.strip_prefix(LEGACY_ASSISTANT_GRP_CALLBACK_PREFIX));
    let Some(rest) = rest else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };

    let Some((target_mode, token)) = rest.split_once(':') else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Ця пропозиція вже неактуальна. Запитайте графік групи помічника у власному приватному чаті."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    };

    let is_private_chat = chat_type.is_some_and(|t| t.eq_ignore_ascii_case("private"));
    let proposal = {
        let rt = assistant.borrow();
        rt.group_proposals.get(&user_id).cloned()
    };

    let valid = user_id > 0
        && is_private_chat
        && chat_id == user_id
        && callback_message_id > 0
        && matches!(target_mode, "private" | "channel")
        && proposal.as_ref().is_some_and(|p| {
            p.chat_id == chat_id
                && p.message_id == callback_message_id
                && p.expires_at_utc > Utc::now()
                && p.token == token
        });

    let Some((proposal, region)) = valid.then_some(proposal).flatten().and_then(|p| {
        let reg = resolve_assistant_group_region(&p.group, config)?;
        Some((p, reg))
    }) else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Ця пропозиція вже неактуальна. Запитайте графік групи помічника у власному приватному чаті."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    };

    let session_key = user_id.to_string();
    if state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&session_key)
    {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Завершіть поточне налаштування або натисніть /cancel, потім знову запитайте графік групи."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    }

    ports.assistant.log_funnel_event(
        FunnelStage::ActionClicked,
        user_id,
        chat_id,
        &proposal.funnel_id,
        Some("group"),
        None,
        true,
    );
    assistant.borrow_mut().clear_proposals(user_id);
    answer_callback_safe(
        ports,
        config,
        callback_id,
        Some("Підтвердьте регіон та групу."),
    )
    .await;
    let _ = leave_assistant_mode_for_navigation(state, assistant, ports, user_id).await?;

    let mut session = SetupSessionState {
        user_id,
        chat_id,
        region_id: Some(region.clone()),
        city: Some(String::new()),
        street: Some(String::new()),
        house: Some(String::new()),
        group_only_setup: true,
        use_chat_fallback_mode: true,
        step: SetupStep::AwaitGroupOnly,
        setup_manual_group_key: proposal.group.group.clone(),
        group_candidates: vec![proposal.group.group.clone()],
        assistant_address_target: target_mode.to_string(),
        setup_wizard_message_id: Some(proposal.message_id),
        assistant_funnel_id: Some(proposal.funnel_id.clone()),
        updated_at_utc: Utc::now(),
        ..SetupSessionState::default()
    };

    state.borrow_mut().upsert_setup_session(session.clone());

    let confirm_text = format!(
        "Регіон: {}\n{}\n\nПідключити сповіщення за цією групою?\n⚠️ Підписка без адреси не отримує сповіщення про зміну групи.",
        sanitize_for_telegram_html(&config.region_display_name(&region)),
        sanitize_for_telegram_html(&build_manual_group_label(&proposal.group.group))
    );
    let rows = vec![
        vec![InlineButton::callback(
            "✅ Підтвердити групу",
            "setup:group:1",
        )],
        vec![InlineButton::callback("❌ Скасувати", "setup:cancel:1")],
    ];
    let rendered = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            &confirm_text,
            &rows,
            SendLane::Interactive,
        )
        .await?;

    if !rendered.success {
        {
            let mut st = state.borrow_mut();
            st.persistent.setup_sessions.remove(&session_key);
            st.state_dirty = true;
        }
        let _ = send_private_text_safe(
            ports,
            config,
            chat_id,
            "Не вдалося відкрити підтвердження. Запитайте графік групи помічника ще раз.",
        )
        .await?;
        return Ok(AssistantCallbackOutcome::Handled);
    }

    if let Some(new_mid) = rendered.message_id.filter(|&id| id > 0) {
        session.setup_wizard_message_id = Some(new_mid);
        session.house_keyboard_message_id = None;
        let mut st = state.borrow_mut();
        if let Some(live) = st.persistent.setup_sessions.get_mut(&session_key) {
            live.setup_wizard_message_id = Some(new_mid);
            live.house_keyboard_message_id = None;
            st.state_dirty = true;
        }
    }

    Ok(AssistantCallbackOutcome::StartGroupConfirmation { session })
}

/// Handles clicks on `asst:choice:<token>:<index>` (and legacy `assistant_choice:*`).
pub async fn try_handle_assistant_choice_callback(
    ctx: crate::assistant::AssistantContext<'_>,
    req: crate::assistant::AssistantCallbackRequest<'_>,
) -> BotResult<AssistantCallbackOutcome> {
    let state = ctx.state;
    let assistant = ctx.assistant;
    let ports = ctx.ports;
    let config = ctx.config;
    let crate::assistant::AssistantCallbackRequest {
        chat_id,
        chat_type,
        user_id,
        callback_message_id,
        callback_id,
        callback_data,
    } = req;
    let Some(data) = callback_data else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };
    let rest = data
        .strip_prefix(ASSISTANT_CHOICE_CALLBACK_PREFIX)
        .or_else(|| data.strip_prefix(LEGACY_ASSISTANT_CHOICE_CALLBACK_PREFIX));
    let Some(rest) = rest else {
        return Ok(AssistantCallbackOutcome::NotMatched);
    };

    let Some((token, idx_str)) = rest.split_once(':') else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Ці варіанти вже неактуальні. Напишіть адресу помічнику ще раз."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    };

    let is_private_chat = chat_type.is_some_and(|t| t.eq_ignore_ascii_case("private"));
    let parsed_index = idx_str.parse::<usize>().ok();
    let proposal = {
        let rt = assistant.borrow();
        rt.choice_proposals.get(&user_id).cloned()
    };

    let valid_choice = parsed_index.and_then(|idx| {
        let p = proposal.as_ref()?;
        if user_id > 0
            && is_private_chat
            && chat_id == user_id
            && callback_message_id > 0
            && p.chat_id == chat_id
            && p.message_id == callback_message_id
            && p.expires_at_utc > Utc::now()
            && p.token == token
        {
            p.choices.get(idx).map(|choice| (p.clone(), choice.clone()))
        } else {
            None
        }
    });

    let Some((proposal, chosen)) = valid_choice else {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Ці варіанти вже неактуальні. Напишіть адресу помічнику ще раз."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    };

    if state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&user_id.to_string())
    {
        answer_callback_safe(
            ports,
            config,
            callback_id,
            Some("Завершіть поточне налаштування або натисніть /cancel, потім оберіть адресу ще раз."),
        )
        .await;
        return Ok(AssistantCallbackOutcome::Handled);
    }

    assistant.borrow_mut().choice_proposals.remove(&user_id);
    answer_callback_safe(ports, config, callback_id, Some("Перевіряю адресу…")).await;
    let _ = ports
        .telegram
        .remove_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            proposal.message_id,
            SendLane::Interactive,
        )
        .await;

    let _ = handle_assistant_command(
        ctx,
        crate::assistant::AssistantCommandInput {
            chat_id,
            user_id,
            raw_question: chosen.follow_up.as_deref().unwrap_or(&chosen.label),
            is_implicit_request: false,
            chosen_address: chosen.address.as_ref(),
            // Clarification-only options (settlement/region) are consumed by the click.
            offered_choices: chosen.address.as_ref().map(|_| proposal.choices.as_slice()),
        },
    )
    .await?;

    Ok(AssistantCallbackOutcome::Handled)
}

/// Durably records `FunnelStage::FirstDelivery` once after Telegram accepts a subscription's first post.
pub async fn try_record_assistant_first_delivery(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    state_handle: &StateHandle,
    subscription: &ChannelSubscriptionState,
    accepted_at_utc: DateTime<Utc>,
) -> BotResult<bool> {
    let Some(funnel_id) = subscription
        .assistant_funnel_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };
    if subscription.assistant_first_delivery_at_utc.is_some() {
        return Ok(false);
    }

    let marked = ports
        .state_store
        .try_mark_assistant_first_delivery(
            &config.state_db_path(),
            &subscription.subscription_id,
            funnel_id,
            accepted_at_utc,
        )
        .await?;
    if !marked {
        return Ok(false);
    }

    let _ = state_handle.post(StateCommand::MarkAssistantFirstDelivery {
        subscription_id: subscription.subscription_id.clone(),
        accepted_at_utc,
    });

    let target_chat = subscription
        .channel_chat_id
        .trim()
        .parse::<i64>()
        .unwrap_or(subscription.owner_user_id);
    ports.assistant.log_funnel_event(
        FunnelStage::FirstDelivery,
        subscription.owner_user_id,
        target_chat,
        funnel_id,
        None,
        Some(&subscription.subscription_id),
        true,
    );
    Ok(true)
}

/// Verifies that a user who started setup from an assistant proposal is authorized for `target_id`.
pub async fn validate_assistant_address_target(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
    target_id: &str,
    target_type: Option<&str>,
) -> BotResult<bool> {
    if session.assistant_address_target.trim().is_empty() {
        return Ok(true);
    }
    let mut allowed = session.user_id > 0 && session.chat_id == session.user_id;
    let ttype = target_type.unwrap_or("").trim().to_ascii_lowercase();
    if ttype == "private" {
        allowed &= target_id.trim() == session.user_id.to_string();
    } else if matches!(
        ttype.as_str(),
        "channel" | "group" | "supergroup" | "private_group" | "private_supergroup"
    ) {
        let member = ports
            .telegram
            .get_chat_member(&config.bot.bot_token, target_id, session.user_id)
            .await?;
        let is_admin = member.success
            && member
                .status
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .is_some_and(|s| matches!(s.as_str(), "administrator" | "creator"));
        allowed &= is_admin;
    } else {
        allowed = false;
    }

    if allowed {
        return Ok(true);
    }
    let _ = send_private_text_safe(
        ports,
        config,
        session.chat_id,
        "Підключити групу або канал може лише їхній адміністратор. Особисті сповіщення доступні у вашому чаті з ботом.",
    )
    .await?;
    Ok(false)
}

/// Resets assistant-bound shared address & manual/suggested group fields on a setup session.
pub fn reset_assistant_address_binding(session: &mut SetupSessionState) {
    if session.assistant_address_target.trim().is_empty() {
        return;
    }
    session.binding_shared_address_id = 0;
    session.setup_manual_group_key.clear();
    session.setup_suggested_group_key.clear();
    session.setup_line_id.clear();
    session.setup_line_label.clear();
}

fn generate_proposal_token() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}
