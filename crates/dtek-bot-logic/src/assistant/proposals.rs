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
use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::data_api_settlement;
use crate::fsm::helpers::retire_inline_controls;
use crate::outage_text::{build_address_label, build_manual_group_label};
use crate::parsing::{
    build_manage_target_payload, sanitize_for_telegram_html, try_normalize_manual_group_key,
    MAIN_MENU_GROUP_BUTTON, MAIN_MENU_SAVED_BUTTON,
};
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
        .iter()
        .find(|(region, source_url)| {
            !source_url.trim().is_empty()
                && source_id_for_region(region) == Some(address.source_id.as_str())
                && data_api_settlement(region, &address.settlement) == address.settlement
                && (!config.requires_city(region) || !address.settlement.trim().is_empty())
                && (!address.street.trim().is_empty() || config.requires_city(region))
        })
        .map(|(region, _)| region.clone())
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
    if user_id <= 0 || chat_id != user_id {
        return Ok(false);
    }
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

/// Invalid suggestions may lead to manual correction, never to a prefilled setup.
async fn send_correction(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
    button: InlineButton,
) -> BotResult<(bool, String)> {
    let result = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            text,
            &[vec![button]],
            SendLane::Interactive,
        )
        .await?;
    let sent = result.success
        || send_private_text_safe(ports, config, chat_id, text)
            .await?
            .success;
    Ok((sent, Uuid::new_v4().to_string()))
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

    if resolve_assistant_address_region(address, config).is_none() {
        assistant.borrow_mut().clear_proposals(user_id);
        return send_correction(
            ports,
            config,
            chat_id,
            text,
            InlineButton::callback("✏️ Уточнити адресу", "manage:add:0"),
        )
        .await;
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
            "📣 У канал чи групу",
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

    if resolve_assistant_group_region(group, config).is_none() {
        assistant.borrow_mut().clear_proposals(user_id);
        return send_correction(
            ports,
            config,
            chat_id,
            text,
            InlineButton::callback("🔢 Обрати групу", "manage:known_group:0"),
        )
        .await;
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
            "📣 У канал чи групу",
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
                shorten_assistant_choice_label(&format!("{}. {}", index + 1, choice.label)),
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

    // The plain-text fallback also offers a numbered list. Bind typed
    // selections to the message Telegram actually accepted.
    let res = if res.success {
        res
    } else {
        send_private_text_safe(ports, config, chat_id, fallback_text).await?
    };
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
    }
    Ok(res.success)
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

/// Check the canonical key against the same catalog at proposal click and final
/// confirmation. An unavailable catalog must not be confused with a retired group.
pub(crate) async fn assistant_group_is_active(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    region: &str,
    group_key: &str,
) -> Option<bool> {
    if try_normalize_manual_group_key(group_key).as_deref() != Some(group_key) {
        return Some(false);
    }
    let groups = if config.data_api_configured() {
        let source_id = source_id_for_region(region)?;
        let api = ports.data_api.as_ref()?;
        api.invalidate_region_cache(source_id);
        let row = api.get_region(source_id).await.ok()?;
        if row.source_id != source_id || row.is_stale {
            return None;
        }
        dtek_core::schedule::active_group_keys(source_id, &row.fact, &row.preset)
    } else {
        crate::fsm::setup_wizard::load_region_group_candidates(ports, config, region).await
    };
    (!groups.is_empty()).then(|| groups.iter().any(|g| g == group_key))
}

enum AddressAccess {
    New,
    Existing(Box<DtekDataApiSubscription>),
    Full(i32, i32),
    Disabled,
    Unavailable,
}

async fn address_access(
    ctx: crate::assistant::AssistantContext<'_>,
    user_id: i64,
    address: &AssistantAddressCandidate,
) -> AddressAccess {
    if !ctx.config.data_api_configured() {
        return AddressAccess::New;
    }
    let Some(api) = &ctx.ports.data_api else {
        return AddressAccess::Unavailable;
    };
    let mut offset = 0;
    loop {
        let page = match api.get_subscriptions(user_id, offset, 100).await {
            Ok(page) if page.user.telegram_id == user_id => page,
            // A first-time user gets an account on explicit wizard confirmation.
            Err(BotLogicError::DataApi {
                status_code: Some(404),
                ..
            }) if offset == 0 => {
                return AddressAccess::New;
            }
            _ => return AddressAccess::Unavailable,
        };
        if !page.user.enabled {
            return AddressAccess::Disabled;
        }
        if let Some(row) = page.subscriptions.into_iter().find(|row| {
            row.source_id == address.source_id
                && row.settlement == address.settlement
                && row.street == address.street
                && row.building == address.building
        }) {
            return if row.id > 0 {
                AddressAccess::Existing(Box::new(row))
            } else {
                AddressAccess::Unavailable
            };
        }
        if let Some(next) = page.next_offset {
            if next <= offset || next >= page.total {
                return AddressAccess::Unavailable;
            }
            offset = next;
            continue;
        }
        let used = page.user.address_count.max(page.total);
        return if used >= page.user.address_limit {
            AddressAccess::Full(used, page.user.address_limit)
        } else {
            AddressAccess::New
        };
    }
}

async fn offer_alternatives(
    ctx: crate::assistant::AssistantContext<'_>,
    req: crate::assistant::AssistantCallbackRequest<'_>,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<AssistantCallbackOutcome> {
    let result = ctx
        .ports
        .telegram
        .send_inline_keyboard(
            &ctx.config.bot.bot_token,
            req.chat_id,
            text,
            rows,
            SendLane::Interactive,
        )
        .await?;
    if result.success {
        ctx.assistant.borrow_mut().clear_proposals(req.user_id);
        retire_inline_controls(ctx.ports, ctx.config, req.chat_id, req.callback_message_id).await;
    } else {
        send_private_text_safe(ctx.ports, ctx.config, req.chat_id, text).await?;
    }
    Ok(AssistantCallbackOutcome::Handled)
}

/// Bind callbacks only to a confirmation Telegram actually accepted. A failed
/// send must leave the offer usable and must never create a phantom wizard.
async fn open_confirmation(
    ctx: crate::assistant::AssistantContext<'_>,
    req: crate::assistant::AssistantCallbackRequest<'_>,
    mut session: SetupSessionState,
    text: &str,
    rows: &[Vec<InlineButton>],
) -> BotResult<AssistantCallbackOutcome> {
    let user_id = req.user_id;
    if ctx
        .state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&user_id.to_string())
    {
        return Ok(AssistantCallbackOutcome::Handled);
    }
    if ctx.state.borrow().is_assistant_mode_enabled(user_id) {
        let target = if session.assistant_address_target == "private" {
            "🔔 Налаштування сповіщень для цього чату"
        } else {
            "📣 Налаштування сповіщень для каналу чи групи"
        };
        crate::fsm::send_main_menu(ctx.state, ctx.ports, ctx.config, req.chat_id, target).await?;
    }
    let rendered = ctx
        .ports
        .telegram
        .send_inline_keyboard(
            &ctx.config.bot.bot_token,
            req.chat_id,
            text,
            rows,
            SendLane::Interactive,
        )
        .await?;
    let Some(mid) = rendered.message_id.filter(|&id| rendered.success && id > 0) else {
        send_private_text_safe(
            ctx.ports,
            ctx.config,
            req.chat_id,
            "Не вдалося показати підтвердження. Натисніть кнопку під відповіддю ще раз.",
        )
        .await?;
        return Ok(AssistantCallbackOutcome::Handled);
    };
    session.setup_wizard_message_id = Some(mid);
    ctx.state.borrow_mut().upsert_setup_session(session.clone());
    leave_assistant_mode_for_navigation(ctx.state, ctx.assistant, ctx.ports, user_id).await?;
    retire_inline_controls(ctx.ports, ctx.config, req.chat_id, req.callback_message_id).await;
    if session.group_only_setup {
        Ok(AssistantCallbackOutcome::StartGroupConfirmation { session })
    } else {
        Ok(AssistantCallbackOutcome::StartAddressConfirmation { session })
    }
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
    answer_callback_safe(ports, config, callback_id, Some("Перевіряю адресу…")).await;
    let owned_address = match address_access(ctx, user_id, &proposal.address).await {
        AddressAccess::Existing(row) if !row.enabled || !row.monitoring_active => {
            if leave_assistant_mode_for_navigation(state, assistant, ports, user_id).await? {
                crate::fsm::send_main_menu(state, ports, config, chat_id, MAIN_MENU_SAVED_BUTTON)
                    .await?;
            }
            retire_inline_controls(ports, config, chat_id, callback_message_id).await;
            let notice = if !row.enabled {
                "Цю адресу призупинено для всіх чатів. Увімкніть її та оберіть чат."
            } else {
                "Збір даних цієї адреси призупинено. Зверніться до адміністратора."
            };
            return Ok(AssistantCallbackOutcome::OwnedAddressPaused {
                address: *row,
                notice: notice.to_owned(),
            });
        }
        AddressAccess::Existing(row) => Some(*row),
        AddressAccess::New => None,
        AddressAccess::Full(used, limit) => {
            let text = format!(
                "Збережено {used} із {limit} адрес. Оберіть збережену адресу або підключіть графік за групою. Для цього не потрібне вільне місце."
            );
            return offer_alternatives(
                ctx,
                req,
                &text,
                &[
                    vec![InlineButton::callback(
                        MAIN_MENU_SAVED_BUTTON,
                        "shared:list:0",
                    )],
                    vec![InlineButton::callback(
                        MAIN_MENU_GROUP_BUTTON,
                        "manage:known_group:0",
                    )],
                ],
            )
            .await;
        }
        AddressAccess::Disabled => {
            send_private_text_safe(ports, config, chat_id,
                "Додавання адрес для вашого облікового запису вимкнено. Зверніться до адміністратора.").await?;
            return Ok(AssistantCallbackOutcome::Handled);
        }
        AddressAccess::Unavailable => {
            send_private_text_safe(
                ports,
                config,
                chat_id,
                "Не вдалося перевірити збережені адреси. Спробуйте ще раз за хвилину.",
            )
            .await?;
            return Ok(AssistantCallbackOutcome::Handled);
        }
    };

    let session = SetupSessionState {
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
        ..SetupSessionState::default()
    };

    let region_label = config.region_display_name(&region);
    let addr_label = build_address_label(
        &region_label,
        &proposal.address.settlement,
        &proposal.address.street,
        &proposal.address.building,
    );
    let question = if owned_address.is_some() {
        "Використати збережену адресу?"
    } else {
        "Перевірте адресу"
    };
    let confirm_text = format!("{question}\n🏠 {}", sanitize_for_telegram_html(&addr_label));
    let rows = vec![
        vec![InlineButton::callback(
            "✅ Підтвердити адресу",
            "setup:confirm:ok",
        )],
        vec![
            InlineButton::callback("Змінити будинок", "setup:confirm:house"),
            InlineButton::callback(
                if proposal.address.street.is_empty() {
                    "Змінити місто"
                } else {
                    "Змінити вулицю"
                },
                "setup:confirm:street",
            ),
        ],
        vec![InlineButton::callback("Скасувати", "setup:cancel:1")],
    ];
    open_confirmation(ctx, req, session, &confirm_text, &rows).await
}

pub(crate) fn group_confirmation(
    config: &BotRuntimeConfig,
    region: &str,
    group_key: &str,
    target_mode: &str,
) -> (String, Vec<Vec<InlineButton>>) {
    let (question, confirm) = if target_mode == "private" {
        ("Підключити графік у цьому чаті?", "🔔 Підключити тут")
    } else {
        ("Підключити графік у канал чи групу?", "Далі до вибору чату")
    };
    let confirm_text = format!(
        "{question}\n📍 {}\n🔌 {}\n\nБез адреси бот не відстежує зміну групи будинку.",
        sanitize_for_telegram_html(&config.region_display_name(region)),
        sanitize_for_telegram_html(&build_manual_group_label(group_key))
    );
    let rows = vec![
        vec![InlineButton::callback(confirm, "setup:group:1")],
        vec![InlineButton::callback("Змінити групу", "setup:back:now")],
        vec![InlineButton::callback("Скасувати", "setup:cancel:1")],
    ];
    (confirm_text, rows)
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
    answer_callback_safe(ports, config, callback_id, Some("Перевіряю групу…")).await;
    let group_key = &proposal.group.group;
    match assistant_group_is_active(ports, config, &region, group_key).await {
        Some(true) => {}
        Some(false) => {
            return offer_alternatives(ctx, req,
                "Цієї групи вже немає в актуальному графіку. Оберіть іншу групу або перевірте адресу.",
                &[
                    vec![InlineButton::callback("🔢 Обрати групу", "manage:known_group:0")],
                    vec![InlineButton::callback("🏠 За адресою", "manage:add:0")],
                ],
            ).await;
        }
        None => {
            send_private_text_safe(
                ports,
                config,
                chat_id,
                "Не вдалося перевірити актуальні групи. Повторіть вибір під відповіддю за хвилину.",
            )
            .await?;
            return Ok(AssistantCallbackOutcome::Handled);
        }
    }

    if target_mode == "private" {
        let existing = {
            let st = state.borrow();
            st.persistent
                .subscriptions
                .values()
                .find(|sub| {
                    sub.owner_user_id == user_id
                        && sub.channel_chat_id == chat_id.to_string()
                        && sub.message_thread_id.is_none()
                        && sub.region_id == region
                        && sub.is_group_only()
                        && sub.manual_group_key.as_ref() == Some(group_key)
                })
                .map(|sub| build_manage_target_payload(&sub.subscription_id, 0))
        };
        if let Some(target) = existing {
            return offer_alternatives(
                ctx,
                req,
                "Цей графік уже додано в особистий чат.",
                &[vec![InlineButton::callback(
                    "⚙️ Налаштування графіка",
                    format!("manage:open:{target}"),
                )]],
            )
            .await;
        }
    }
    let session = SetupSessionState {
        user_id,
        chat_id,
        region_id: Some(region.clone()),
        city: Some(String::new()),
        street: Some(String::new()),
        house: Some(String::new()),
        group_only_setup: true,
        use_chat_fallback_mode: true,
        step: SetupStep::AwaitGroupOnly,
        setup_manual_group_key: group_key.clone(),
        group_candidates: vec![group_key.clone()],
        assistant_address_target: target_mode.to_string(),
        assistant_funnel_id: Some(proposal.funnel_id.clone()),
        ..SetupSessionState::default()
    };
    let (confirm_text, rows) = group_confirmation(config, &region, group_key, target_mode);
    open_confirmation(ctx, req, session, &confirm_text, &rows).await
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

    answer_callback_safe(ports, config, callback_id, Some("Перевіряю адресу…")).await;
    resolve_choice(ctx, user_id, &proposal, &chosen).await?;
    Ok(AssistantCallbackOutcome::Handled)
}

pub(super) async fn resolve_choice(
    ctx: crate::assistant::AssistantContext<'_>,
    user_id: i64,
    proposal: &AssistantChoiceProposal,
    chosen: &AssistantAddressChoice,
) -> BotResult<()> {
    // Telegram's callback acknowledgement yields control. A newer query or
    // navigation may already have superseded this set of choices.
    let active = || {
        ctx.assistant
            .borrow()
            .choice_proposals
            .get(&user_id)
            .is_some_and(|current| current.token == proposal.token)
    };
    if !active() || proposal.expires_at_utc <= Utc::now() {
        return Ok(());
    }
    let _ = handle_assistant_command(
        ctx,
        crate::assistant::AssistantCommandInput {
            chat_id: proposal.chat_id,
            user_id,
            raw_question: chosen.follow_up.as_deref().unwrap_or(&chosen.label),
            is_implicit_request: false,
            chosen_address: chosen.address.as_ref(),
            // Clarification-only options (settlement/region) are consumed by the click.
            offered_choices: chosen.address.as_ref().map(|_| proposal.choices.as_slice()),
        },
    )
    .await?;

    // Keep the keyboard usable on a temporary error. A successful lookup
    // replaces the choices or explicitly invalidates the previous actions.
    if !active() {
        retire_inline_controls(ctx.ports, ctx.config, proposal.chat_id, proposal.message_id).await;
    }
    Ok(())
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
        allowed &= session.assistant_address_target == "private"
            && target_id.trim() == session.user_id.to_string();
    } else if session.assistant_address_target == "channel"
        && matches!(
            ttype.as_str(),
            "channel" | "group" | "supergroup" | "private_group" | "private_supergroup"
        )
    {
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
        if session.assistant_address_target == "private" {
            "Ви обрали особисті сповіщення. Вони доступні лише у вашому чаті з ботом."
        } else {
            "Ви обрали канал чи групу. Підключити чат може лише його адміністратор."
        },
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

#[cfg(test)]
mod setup_tests {
    use super::*;
    use crate::assistant::{AssistantCallbackRequest, AssistantContext};
    use crate::state::BotRuntimeState;
    use crate::test_doubles::{MockBotHarness, RecordedTelegramCall};
    use dtek_core::models::{DtekDataApiRegionSchedule, DtekDataApiUser};
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn config() -> BotRuntimeConfig {
        let mut config = BotRuntimeConfig::default();
        config.data_api.enabled = true;
        config.data_api.base_url = "https://example.invalid".into();
        config.data_api.service_token = "fixture".into();
        config
            .bot
            .region_sources
            .insert("kyiv".into(), "https://example.invalid/kyiv".into());
        config.bot.regions_without_city = vec!["kyiv".into()];
        config
    }

    fn req(data: &str) -> AssistantCallbackRequest<'_> {
        AssistantCallbackRequest {
            chat_id: 42,
            user_id: 42,
            chat_type: Some("private"),
            callback_id: "cb",
            callback_message_id: 77,
            callback_data: Some(data),
        }
    }

    fn full_account(harness: &MockBotHarness) {
        harness.data_api.users.lock().insert(
            42,
            DtekDataApiUser {
                telegram_id: 42,
                enabled: true,
                address_count: 5,
                address_limit: 5,
                ..Default::default()
            },
        );
        harness.data_api.subscriptions.lock().insert(
            42,
            (1..=5)
                .map(|id| DtekDataApiSubscription {
                    id,
                    source_id: "dtek-kyiv".into(),
                    street: "Хрещатик".into(),
                    building: id.to_string(),
                    enabled: true,
                    monitoring_active: true,
                    ..Default::default()
                })
                .collect(),
        );
    }

    fn address(building: &str) -> AssistantAddressProposal {
        AssistantAddressProposal {
            token: "token".into(),
            chat_id: 42,
            message_id: 77,
            address: AssistantAddressCandidate {
                source_id: "dtek-kyiv".into(),
                settlement: String::new(),
                street: "Хрещатик".into(),
                building: building.into(),
            },
            expires_at_utc: Utc::now() + Duration::minutes(1),
            funnel_id: "test".into(),
        }
    }

    #[tokio::test]
    async fn invalid_suggestion_can_be_corrected_only_in_the_owners_chat() -> TestResult {
        let harness = MockBotHarness::new();
        let state = Rc::new(RefCell::new(BotRuntimeState::new().0));
        let assistant = Rc::new(RefCell::new(AssistantRuntime::default()));
        let ctx = AssistantContext {
            state: &state,
            assistant: &assistant,
            ports: &harness.ports(),
            config: &config(),
        };
        assistant
            .borrow_mut()
            .address_proposals
            .insert(42, address("1"));
        let reply = AssistantAddressReply {
            text: "Уточніть будинок".into(),
            address: Some(address("").address),
            group: None,
            choices: None,
            clear_previous_actions: false,
        };
        assert!(!deliver_assistant_reply(ctx, 43, 42, &reply.text, &reply, None).await?);
        assert!(harness.telegram.recorded_calls().is_empty());
        assert!(deliver_assistant_reply(ctx, 42, 42, &reply.text, &reply, None).await?);
        assert!(assistant.borrow().address_proposals.is_empty());
        assert!(harness
            .telegram
            .recorded_calls()
            .iter()
            .any(|call| matches!(
                call, RecordedTelegramCall::SendInlineKeyboard {rows, ..}
                    if rows.iter().flatten().any(|btn| matches!(btn,
                    InlineButton::Callback {data, ..} if data == "manage:add:0"))
            )));
        Ok(())
    }

    #[tokio::test]
    async fn full_account_reuses_the_owned_address_and_restores_navigation() -> TestResult {
        let harness = MockBotHarness::new();
        full_account(&harness);
        let state = Rc::new(RefCell::new(BotRuntimeState::new().0));
        let assistant = Rc::new(RefCell::new(AssistantRuntime::default()));
        let ctx = AssistantContext {
            state: &state,
            assistant: &assistant,
            ports: &harness.ports(),
            config: &config(),
        };
        let click = req("asst:addr:private:token");
        assistant
            .borrow_mut()
            .address_proposals
            .insert(42, address("6"));
        try_handle_assistant_callback(ctx, click).await?;
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        assert!(harness.telegram.recorded_calls().iter().any(|call| matches!(
            call, RecordedTelegramCall::SendInlineKeyboard {text, rows, ..}
            if text.contains("5 із 5") && rows.iter().flatten().any(|btn| matches!(btn, InlineButton::Callback{data, ..} if data == "manage:known_group:0"))
        )));
        state.borrow_mut().set_assistant_mode_enabled(42, true);
        assistant
            .borrow_mut()
            .address_proposals
            .insert(42, address("5"));
        assert!(matches!(try_handle_assistant_callback(ctx, click).await?,
            AssistantCallbackOutcome::StartAddressConfirmation{session} if session.binding_shared_address_id == 5
                && session.setup_line_id.is_empty() && session.setup_manual_group_key.is_empty()
        ));
        assert!(!state.borrow().is_assistant_mode_enabled(42));
        assert!(harness.telegram.recorded_calls().iter().any(|call| matches!(
            call, RecordedTelegramCall::SendReplyKeyboard{buttons, ..}
                if buttons == &crate::fsm::build_main_menu_buttons(&state.borrow(), ctx.config, 42)
        )));
        assert_eq!(harness.data_api.subscriptions.lock()[&42].len(), 5);
        Ok(())
    }

    #[tokio::test]
    async fn failed_delivery_and_paused_address_do_not_start_a_wizard() -> TestResult {
        let harness = MockBotHarness::new();
        full_account(&harness);
        let state = Rc::new(RefCell::new(BotRuntimeState::new().0));
        let assistant = Rc::new(RefCell::new(AssistantRuntime::default()));
        let ctx = AssistantContext {
            state: &state,
            assistant: &assistant,
            ports: &harness.ports(),
            config: &config(),
        };
        let click = req("asst:addr:private:token");
        assistant
            .borrow_mut()
            .address_proposals
            .insert(42, address("1"));
        harness.telegram.fail_chats_403.lock().push("42".into());
        try_handle_assistant_callback(ctx, click).await?;
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        assert!(assistant.borrow().address_proposals.contains_key(&42));
        harness.telegram.fail_chats_403.lock().clear();
        harness
            .data_api
            .users
            .lock()
            .get_mut(&42)
            .ok_or("missing user fixture")?
            .enabled = false;
        try_handle_assistant_callback(ctx, click).await?;
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        harness
            .data_api
            .users
            .lock()
            .get_mut(&42)
            .ok_or("missing user fixture")?
            .enabled = true;
        harness
            .data_api
            .subscriptions
            .lock()
            .get_mut(&42)
            .ok_or("missing user fixture")?[0]
            .enabled = false;
        assert!(matches!(
            try_handle_assistant_callback(ctx, click).await?,
            AssistantCallbackOutcome::OwnedAddressPaused { .. }
        ));
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn group_click_checks_the_active_catalog_and_owner_without_using_an_address_slot(
    ) -> TestResult {
        let harness = MockBotHarness::new();
        full_account(&harness);
        let state = Rc::new(RefCell::new(BotRuntimeState::new().0));
        let assistant = Rc::new(RefCell::new(AssistantRuntime::default()));
        let ctx = AssistantContext {
            state: &state,
            assistant: &assistant,
            ports: &harness.ports(),
            config: &config(),
        };
        let click = req("asst:grp:private:token");
        let proposal = AssistantGroupProposal {
            token: "token".into(),
            chat_id: 42,
            message_id: 77,
            group: AssistantGroupCandidate {
                source_id: "dtek-kyiv".into(),
                group: "GPV3.2".into(),
            },
            expires_at_utc: Utc::now() + Duration::minutes(1),
            funnel_id: "test".into(),
        };
        assistant
            .borrow_mut()
            .group_proposals
            .insert(42, proposal.clone());
        try_handle_assistant_callback(
            ctx,
            AssistantCallbackRequest {
                chat_id: 43,
                ..click
            },
        )
        .await?;
        assert!(harness.data_api.get_region_calls.lock().is_empty());
        try_handle_assistant_callback(ctx, click).await?;
        assert!(assistant.borrow().group_proposals.contains_key(&42));
        let mut region = DtekDataApiRegionSchedule {
            source_id: "dtek-kyiv".into(),
            fact: json!({"data":{"1735689600":{"GPV13.2":{"1":"yes"}}}}),
            preset: json!({"sch_names":{"GPV3.2":"Група 3.2"}}),
            ..Default::default()
        };
        harness
            .data_api
            .regions
            .lock()
            .insert("dtek-kyiv".into(), region.clone());
        try_handle_assistant_callback(ctx, click).await?;
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        assert!(!assistant.borrow().group_proposals.contains_key(&42));
        region.fact["data"]["1735689600"]["GPV3.2"] = json!({"1":"yes"});
        harness
            .data_api
            .regions
            .lock()
            .insert("dtek-kyiv".into(), region);
        assistant
            .borrow_mut()
            .group_proposals
            .insert(42, proposal.clone());
        state.borrow_mut().persistent.subscriptions.insert(
            "local".into(),
            ChannelSubscriptionState {
                subscription_id: "local".into(),
                owner_user_id: 42,
                channel_chat_id: "42".into(),
                region_id: "kyiv".into(),
                manual_group_key: Some("GPV3.2".into()),
                ..Default::default()
            },
        );
        try_handle_assistant_callback(ctx, click).await?;
        assert!(state.borrow().persistent.setup_sessions.is_empty());
        assert!(harness.telegram.recorded_calls().iter().any(|call| matches!(
            call, RecordedTelegramCall::SendInlineKeyboard{rows, ..} if rows.iter().flatten().any(|btn| matches!(btn,
            InlineButton::Callback {data, ..} if data == "manage:open:local|0"))
        )));
        assistant.borrow_mut().group_proposals.insert(42, proposal);
        let outcome = try_handle_assistant_callback(ctx, req("asst:grp:channel:token")).await?;
        let AssistantCallbackOutcome::StartGroupConfirmation { session } = outcome else {
            return Err("expected a group confirmation".into());
        };
        assert!(session.group_only_setup);
        assert_eq!(session.binding_shared_address_id, 0);
        assert!(
            !validate_assistant_address_target(
                ctx.ports,
                ctx.config,
                &session,
                "42",
                Some("private")
            )
            .await?
        );
        assert_eq!(harness.data_api.subscriptions.lock()[&42].len(), 5);
        Ok(())
    }
}
