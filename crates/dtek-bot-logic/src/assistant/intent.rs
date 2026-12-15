//! Free-text assistant dispatch, OpenAI intent routing (`{command, args, reason, confidence}`),
//! and AI address wizard parsing (`{isAddressRequest, regionId, city, street, house, confidence}`).
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs` (lines 3499–3890, 9224–9672).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{json, Value};
use tracing::{debug, info};

use dtek_core::models::{SetupSessionState, SetupStep};
use dtek_core::text::normalize_search_text;

use crate::assistant::{
    help::try_handle_local_assistant_help,
    mode::{
        handle_assistant_command, normalize_ai_notification_text, normalize_assistant_question,
        resolve_assistant_availability_issue, resolve_openai_availability_issue,
    },
    AssistantRuntime,
};
use crate::error::BotResult;
use crate::parsing::{
    contains_cyrillic, is_house_like_input, strip_city_prefix, strip_house_prefix,
    strip_street_prefix, SUPPORTED_INTENT_ROUTING_COMMANDS,
};
use crate::ports::{BotPorts, BotRuntimeConfig};
use crate::state::BotRuntimeState;

/// Parsed result returned by OpenAI intent routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentRoutingResult {
    pub command: String,
    pub args: String,
    pub reason: String,
    pub confidence: Option<String>,
}

/// Raw structured fields parsed from OpenAI address wizard JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressWizardParseResult {
    pub is_address_request: bool,
    pub region_id: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub confidence: String,
}

/// Normalized address components ready to feed sequentially into the setup wizard FSM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressWizardSteps {
    pub region: Option<String>,
    pub city: Option<String>,
    pub street: Option<String>,
    pub house: Option<String>,
}

impl AddressWizardSteps {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.region.is_none()
            && self.city.is_none()
            && self.street.is_none()
            && self.house.is_none()
    }
}

/// Outcome of routing an ordinary free-text private message through the assistant layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreeTextRoutingOutcome {
    /// Free text was not claimed by assistant, local help, intent routing, or address wizard.
    NotHandled,
    /// Message was handled directly by assistant mode, local help, or assistant auto-reply.
    HandledByAssistant,
    /// Intent router mapped the free text to a supported bot slash command for the FSM dispatcher.
    RoutedCommand {
        command: String,
        args: String,
        reason: String,
    },
    /// Free text looks like a standalone address; caller should start setup and feed the wizard.
    StartAddressWizard { raw_input: String },
}

/// Entry point for free-text private messages outside an active setup/broadcast session.
pub async fn try_handle_assistant_free_text(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    text: &str,
) -> BotResult<FreeTextRoutingOutcome> {
    if user_id <= 0 || chat_id != user_id {
        return Ok(FreeTextRoutingOutcome::NotHandled);
    }
    let trimmed = text.trim();
    let ctx = crate::assistant::AssistantContext {
        state,
        assistant,
        ports,
        config,
    };
    let in_mode = state.borrow().is_assistant_mode_enabled(user_id);
    let auto = config.bot.open_ai_assistant_auto_reply_on_free_text
        && !trimmed.starts_with('/')
        && resolve_assistant_availability_issue(&config.bot).is_none();
    let detail = if (in_mode || auto) && !trimmed.is_empty() && !trimmed.starts_with('/') {
        use super::selection::Detail;
        match super::selection::route_detail(ctx, user_id, trimmed).await? {
            Detail::Answered => return Ok(FreeTextRoutingOutcome::HandledByAssistant),
            Detail::Forward => true,
            Detail::Other => false,
        }
    } else {
        false
    };
    if !trimmed.is_empty()
        && (in_mode || (auto && (detail || super::mode::tracking_request(trimmed))))
    {
        let handled = handle_assistant_command(
            ctx,
            crate::assistant::AssistantCommandInput::simple(chat_id, user_id, trimmed),
        )
        .await?;
        return Ok(if handled {
            FreeTextRoutingOutcome::HandledByAssistant
        } else {
            FreeTextRoutingOutcome::NotHandled
        });
    }

    if try_handle_local_assistant_help(state, assistant, ports, config, chat_id, user_id, text)
        .await?
    {
        return Ok(FreeTextRoutingOutcome::HandledByAssistant);
    }

    let intent_routing_enabled = config.bot.open_ai_intent_routing_enabled;
    let assistant_auto_reply_enabled = config.bot.open_ai_assistant_auto_reply_on_free_text;
    let address_wizard_enabled = config.bot.open_ai_address_wizard_enabled;

    if trimmed.is_empty() || trimmed.starts_with('/') {
        return Ok(FreeTextRoutingOutcome::NotHandled);
    }
    // Schedule history is a local lookup even when all model features are disabled.
    if dtek_ai::AssistantReplyEvidence::is_changes_request(trimmed)
        || ((intent_routing_enabled || assistant_auto_reply_enabled)
            && dtek_ai::AssistantReplyEvidence::is_unrelated_task(trimmed))
    {
        handle_assistant_command(
            ctx,
            crate::assistant::AssistantCommandInput::simple(chat_id, user_id, trimmed),
        )
        .await?;
        return Ok(FreeTextRoutingOutcome::HandledByAssistant);
    }

    if !intent_routing_enabled && !assistant_auto_reply_enabled && !address_wizard_enabled {
        return Ok(FreeTextRoutingOutcome::NotHandled);
    }
    if address_wizard_enabled
        && config.is_admin(user_id)
        && looks_like_standalone_address_candidate(trimmed)
        && resolve_openai_availability_issue(&config.bot).is_none()
    {
        info!(
            input_chars = trimmed.chars().count(),
            "Address wizard free-form setup candidate detected"
        );
        return Ok(FreeTextRoutingOutcome::StartAddressWizard {
            raw_input: trimmed.to_string(),
        });
    }

    if is_likely_address_like_input(trimmed) {
        return Ok(FreeTextRoutingOutcome::NotHandled);
    }
    if trimmed.chars().count() < 6 && !trimmed.contains('?') {
        return Ok(FreeTextRoutingOutcome::NotHandled);
    }

    if intent_routing_enabled {
        if let Some(routed) =
            try_handle_intent_routing(state, ports, config, chat_id, user_id, trimmed).await?
        {
            if routed.command.eq_ignore_ascii_case("/ask") {
                let _ = handle_assistant_command(
                    ctx,
                    crate::assistant::AssistantCommandInput::simple(chat_id, user_id, &routed.args),
                )
                .await?;
                return Ok(FreeTextRoutingOutcome::HandledByAssistant);
            }
            return Ok(FreeTextRoutingOutcome::RoutedCommand {
                command: routed.command,
                args: routed.args,
                reason: routed.reason,
            });
        }
    }

    if !assistant_auto_reply_enabled {
        return Ok(FreeTextRoutingOutcome::NotHandled);
    }

    let handled = handle_assistant_command(
        ctx,
        crate::assistant::AssistantCommandInput {
            chat_id,
            user_id,
            raw_question: trimmed,
            is_implicit_request: true,
            chosen_address: None,
            offered_choices: None,
        },
    )
    .await?;
    Ok(if handled {
        FreeTextRoutingOutcome::HandledByAssistant
    } else {
        FreeTextRoutingOutcome::NotHandled
    })
}

/// Calls `ports.assistant.route_intent` and parses/validates `{command, args, reason, confidence}`.
pub async fn try_handle_intent_routing(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    normalized_text: &str,
) -> BotResult<Option<IntentRoutingResult>> {
    if user_id <= 0 || chat_id != user_id {
        return Ok(None);
    }
    if !config.bot.open_ai_intent_routing_enabled || !config.is_admin(user_id) {
        return Ok(None);
    }
    if normalized_text.trim().is_empty() {
        return Ok(None);
    }
    if resolve_assistant_availability_issue(&config.bot).is_some() {
        return Ok(None);
    }

    let prepared_input = normalize_assistant_question(
        normalized_text,
        config.bot.open_ai_intent_routing_max_input_chars,
    );
    if prepared_input.is_empty() {
        return Ok(None);
    }

    let user_prompt = {
        let st = state.borrow();
        build_intent_routing_user_prompt(&st, config, user_id, &prepared_input)
    };

    let raw_ai = ports
        .assistant
        .route_intent(
            build_intent_routing_system_prompt(),
            &user_prompt,
            &config.bot,
        )
        .await?;
    let Some(normalized_resp) = normalize_ai_notification_text(raw_ai.as_deref(), 700) else {
        return Ok(None);
    };

    let Some(mut parsed) = try_parse_intent_routing_result(&normalized_resp) else {
        debug!(
            response_chars = normalized_resp.chars().count(),
            "Intent routing response could not be parsed"
        );
        return Ok(None);
    };

    if parsed.command.eq_ignore_ascii_case("/none") {
        return Ok(None);
    }
    if parsed.command.eq_ignore_ascii_case("/ask") && parsed.args.trim().is_empty() {
        parsed.args = prepared_input;
    }

    info!(
        command = %parsed.command,
        args_chars = parsed.args.chars().count(),
        "Intent routing matched command"
    );
    Ok(Some(parsed))
}

/// Calls `ports.assistant.parse_address_wizard` during an active setup session and extracts normalized steps.
pub async fn try_handle_address_wizard(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    session: &SetupSessionState,
    input: &str,
) -> BotResult<Option<AddressWizardSteps>> {
    if !config.bot.open_ai_address_wizard_enabled
        || !config.is_admin(session.user_id)
        || matches!(
            session.step,
            SetupStep::AwaitChannel | SetupStep::AwaitAddressConfirmation
        )
    {
        return Ok(None);
    }

    let normalized_input = input.trim();
    if !should_try_address_wizard_for_setup_input(session.step, normalized_input) {
        return Ok(None);
    }
    if resolve_openai_availability_issue(&config.bot).is_some() {
        return Ok(None);
    }

    let prepared_input = normalize_assistant_question(
        normalized_input,
        config.bot.open_ai_address_wizard_max_input_chars,
    );
    if prepared_input.is_empty() {
        return Ok(None);
    }

    let user_prompt = build_address_wizard_user_prompt(session, config, &prepared_input);
    let raw_ai = ports
        .assistant
        .parse_address_wizard(
            build_address_wizard_system_prompt(),
            &user_prompt,
            &config.bot,
        )
        .await?;
    let Some(normalized_resp) = normalize_ai_notification_text(raw_ai.as_deref(), 900) else {
        return Ok(None);
    };

    let Some(parsed) = try_parse_address_wizard_result(&normalized_resp) else {
        debug!("Address wizard response could not be parsed");
        return Ok(None);
    };

    let city = normalize_address_wizard_city(&parsed.city);
    let street = normalize_address_wizard_street(&parsed.street);
    let house = normalize_address_wizard_house(&parsed.house);
    let mut region =
        resolve_address_wizard_region_input(&parsed.region_id, &prepared_input, config);

    if !parsed.is_address_request
        && region.is_empty()
        && city.is_empty()
        && street.is_empty()
        && house.is_empty()
    {
        return Ok(None);
    }

    if session.step == SetupStep::AwaitRegion
        && region.is_empty()
        && config.bot.region_sources.len() == 1
    {
        if let Some(only_region) = config.bot.region_sources.keys().next() {
            region = only_region.clone();
        }
    }

    let steps = AddressWizardSteps {
        region: (!region.is_empty()).then_some(region),
        city: (!city.is_empty()).then_some(city),
        street: (!street.is_empty()).then_some(street),
        house: (!house.is_empty()).then_some(house),
    };

    Ok((!steps.is_empty()).then_some(steps))
}

// ── Prompts & pure parsers ───────────────────────────────────────────────────

#[must_use]
pub fn build_intent_routing_system_prompt() -> &'static str {
    "Перетвори фразу на одну команду бота про відключення. Для перегляду графіка обирай /schedule, для додавання графіка /add, для нової адреси /setup, для відомої групи відключень /group, для збережених адрес /manage, для меню «Ще» /settings. Інші дозволені команди — /status, /sync, /help, /cancel, /edit, /setgroup, /admin, /ask, /none. Для аналітичних питань про графік чи адреси обирай /ask. Якщо не впевнений або текст сторонній, обирай /none. Поверни тільки JSON {\"command\":\"...\",\"args\":\"...\",\"reason\":\"...\"}. Якщо користувач не вказав id чи групу, передай порожній args."
}

#[must_use]
pub fn build_intent_routing_user_prompt(
    state: &BotRuntimeState,
    config: &BotRuntimeConfig,
    user_id: i64,
    text: &str,
) -> String {
    let payload = json!({
        "input": text,
        "subscriptionCount": state.owned_subscriptions(user_id).len(),
        "hasActiveSetupSession": state.persistent.setup_sessions.contains_key(&user_id.to_string()),
        "advancedMenuEnabled": state.is_advanced_menu_enabled(user_id),
        "isAdmin": config.is_admin(user_id),
    });
    format!(
        "Визнач інтенцію користувача для роутингу команди Telegram-бота. Відповідь поверни ТІЛЬКИ у JSON.\nКонтекст:\n{payload}"
    )
}

#[must_use]
pub fn build_address_wizard_system_prompt() -> &'static str {
    "Ти AI-майстер додавання адреси в Telegram-бот. Поверни лише JSON-об'єкт без markdown: {\"isAddressRequest\":true|false,\"regionId\":\"\",\"city\":\"\",\"street\":\"\",\"house\":\"\",\"confidence\":\"high|medium|low\"}. regionId має бути одним з переданих regionId або порожнім рядком. Якщо вхід не схожий на адресу, поверни isAddressRequest=false і порожні поля."
}

#[must_use]
pub fn build_address_wizard_user_prompt(
    session: &SetupSessionState,
    config: &BotRuntimeConfig,
    input: &str,
) -> String {
    let regions: Vec<Value> = config
        .ordered_regions()
        .into_iter()
        .map(|(region_id, display_name)| {
            json!({
                "regionId": region_id,
                "displayName": display_name,
            })
        })
        .collect();
    let payload = json!({
        "input": input,
        "setupStep": format!("{:?}", session.step),
        "selectedRegionId": session.region_id.as_deref().unwrap_or(""),
        "selectedCity": session.city.as_deref().unwrap_or(""),
        "selectedStreet": session.street.as_deref().unwrap_or(""),
        "regions": regions,
    });
    format!(
        "Розпізнай адресу з вхідної фрази для майстра Telegram-бота. Поверни лише JSON за схемою з system prompt. Контекст:\n{payload}"
    )
}

/// Parses an intent routing JSON object (`{command, args, reason?, confidence?}`)
/// and validates `command` against `SUPPORTED_INTENT_ROUTING_COMMANDS`.
#[must_use]
pub fn try_parse_intent_routing_result(raw_response: &str) -> Option<IntentRoutingResult> {
    let root = try_parse_json_object(raw_response)?;
    let mut command = read_json_string(&root, "command")?
        .trim()
        .to_ascii_lowercase();
    if command.is_empty() {
        return None;
    }
    if !command.starts_with('/') {
        command.insert(0, '/');
    }
    if !SUPPORTED_INTENT_ROUTING_COMMANDS
        .iter()
        .any(|&supported| supported.eq_ignore_ascii_case(&command))
    {
        return None;
    }

    let args = read_json_string(&root, "args").unwrap_or_default();
    let reason = read_json_string(&root, "reason").unwrap_or_default();
    let confidence = read_json_string(&root, "confidence");

    Some(IntentRoutingResult {
        command,
        args,
        reason,
        confidence,
    })
}

/// Parses an address wizard JSON object (`{isAddressRequest, regionId/region, city, street, house, confidence}`).
#[must_use]
pub fn try_parse_address_wizard_result(raw_response: &str) -> Option<AddressWizardParseResult> {
    let root = try_parse_json_object(raw_response)?;
    let is_address_request = read_json_bool(&root, "isAddressRequest")
        .or_else(|| read_json_bool(&root, "is_address_request"))
        .unwrap_or(false);
    let region_id = read_json_string(&root, "regionId")
        .or_else(|| read_json_string(&root, "region"))
        .or_else(|| read_json_string(&root, "region_id"))
        .unwrap_or_default();
    let city = read_json_string(&root, "city").unwrap_or_default();
    let street = read_json_string(&root, "street").unwrap_or_default();
    let house = read_json_string(&root, "house").unwrap_or_default();
    let confidence = read_json_string(&root, "confidence").unwrap_or_default();

    Some(AddressWizardParseResult {
        is_address_request,
        region_id,
        city,
        street,
        house,
        confidence,
    })
}

/// Determines whether a free-form input during setup should be passed to the AI address wizard.
#[must_use]
pub fn should_try_address_wizard_for_setup_input(step: SetupStep, input: &str) -> bool {
    let normalized = input.trim();
    if normalized.chars().count() < 8 || normalized.starts_with('/') {
        return false;
    }
    if !normalized.chars().any(char::is_alphabetic) {
        return false;
    }
    let tokens_count = normalized.split_whitespace().count();
    if tokens_count < 2 && !normalized.contains(',') {
        return false;
    }
    let has_digit = normalized.chars().any(|c| c.is_ascii_digit());
    let has_street_marker = contains_address_street_marker(normalized);
    if step == SetupStep::AwaitHouse {
        if is_likely_address_like_input(normalized) {
            return false;
        }
        return has_digit && tokens_count >= 2;
    }
    has_digit || has_street_marker
}

/// Heuristic detecting standalone Ukrainian address messages outside setup (`LooksLikeStandaloneAddressCandidate`).
#[must_use]
pub fn looks_like_standalone_address_candidate(text: &str) -> bool {
    let normalized = text.trim();
    if normalized.chars().count() < 10 || normalized.contains('?') {
        return false;
    }
    let lowered = normalized.to_lowercase();
    const QUESTION_PREFIXES: &[&str] = &[
        "що ",
        "як ",
        "коли ",
        "чому ",
        "де ",
        "скільки ",
        "який ",
        "яка ",
        "яке ",
        "які ",
        "what ",
        "how ",
        "when ",
        "why ",
        "where ",
    ];
    if QUESTION_PREFIXES.iter().any(|p| lowered.starts_with(p)) {
        return false;
    }
    if !normalized.chars().any(char::is_alphabetic)
        || !normalized.chars().any(|c| c.is_ascii_digit())
    {
        return false;
    }

    let tokens: Vec<&str> = normalized
        .split([' ', '\t', ','])
        .filter(|t| !t.is_empty())
        .collect();
    if !(3..=8).contains(&tokens.len()) {
        return false;
    }

    let (Some(&trailing_raw), Some(&street_raw)) = (
        tokens.last(),
        tokens.len().checked_sub(2).and_then(|i| tokens.get(i)),
    ) else {
        return false;
    };

    let trailing = trailing_raw.trim().trim_matches([';', ':', '.']);
    let trailing_stripped = strip_house_prefix(trailing);
    if !is_house_like_input(&trailing_stripped) {
        return false;
    }

    let street_like = street_raw.trim().trim_matches([';', ':', '.']);
    if street_like.chars().count() < 3 || !street_like.chars().any(char::is_alphabetic) {
        return false;
    }

    contains_address_street_marker(normalized) || contains_cyrillic(street_like)
}

/// Returns `true` for short house-number-like or numeric-only strings that shouldn't trigger AI chat.
#[must_use]
pub fn is_likely_address_like_input(text: &str) -> bool {
    let normalized = text.trim();
    if normalized.is_empty() || normalized.chars().count() > 24 {
        return false;
    }
    if is_house_like_input(normalized) {
        return true;
    }
    let mut has_digit = false;
    let mut has_letter = false;
    for ch in normalized.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch.is_alphabetic() {
            has_letter = true;
        } else if matches!(ch, ' ' | '/' | '-' | '\\' | '.') {
            continue;
        } else {
            return false;
        }
    }
    has_digit && !has_letter
}

/// Checks for common Ukrainian street type markers (`вул`, `просп`, `бульвар`, `пров`, `набереж`).
#[must_use]
pub fn contains_address_street_marker(input: &str) -> bool {
    let lower = input.to_lowercase();
    lower.contains("вул")
        || lower.contains("вулиц")
        || lower.contains("просп")
        || lower.contains("бульвар")
        || lower.contains("пров")
        || lower.contains("набереж")
}

#[must_use]
pub fn normalize_address_wizard_city(value: &str) -> String {
    let comp = normalize_address_wizard_component(value, 120);
    if comp.is_empty() {
        return String::new();
    }
    strip_city_prefix(&comp)
}

#[must_use]
pub fn normalize_address_wizard_street(value: &str) -> String {
    let comp = normalize_address_wizard_component(value, 140);
    if comp.is_empty() {
        return String::new();
    }
    strip_street_prefix(&comp)
}

#[must_use]
pub fn normalize_address_wizard_house(value: &str) -> String {
    let comp = normalize_address_wizard_component(value, 40);
    if comp.is_empty() {
        return String::new();
    }
    let mut stripped = strip_house_prefix(&comp);
    if stripped.chars().count() > 4 {
        let lowered = stripped.to_lowercase();
        if let Some(byte_idx) = lowered.find("кв") {
            if byte_idx > 0 {
                // Convert matched byte offset in lowered string safely via char prefix count.
                let prefix_chars = lowered.get(..byte_idx).map_or(0, |s| s.chars().count());
                stripped = stripped
                    .chars()
                    .take(prefix_chars)
                    .collect::<String>()
                    .trim()
                    .to_string();
            }
        }
    }
    stripped
}

/// Resolves a wizard-extracted region candidate (or original input) to a configured region ID.
#[must_use]
pub fn resolve_address_wizard_region_input(
    region_candidate: &str,
    original_input: &str,
    config: &BotRuntimeConfig,
) -> String {
    let trimmed = region_candidate.trim();
    if !trimmed.is_empty() {
        if let Some(exact) = try_resolve_region(trimmed, config) {
            return exact;
        }
    }

    let regions = config.ordered_regions();
    let mut candidates = Vec::new();
    if !trimmed.is_empty() {
        candidates.push(trimmed);
    }
    let trimmed_orig = original_input.trim();
    if !trimmed_orig.is_empty() {
        candidates.push(trimmed_orig);
    }

    for candidate in candidates {
        let tokens = tokenize_region_matching_value(candidate);
        if tokens.is_empty() {
            continue;
        }
        let mut matched: Vec<String> = Vec::new();
        for (region_id, display_name) in &regions {
            let id_tokens = tokenize_region_matching_value(region_id);
            let disp_tokens = tokenize_region_matching_value(display_name);
            let is_match = id_tokens.iter().any(|t| tokens.contains(t))
                || disp_tokens.iter().any(|t| tokens.contains(t));
            if is_match && !matched.iter().any(|m| m.eq_ignore_ascii_case(region_id)) {
                matched.push(region_id.clone());
            }
        }
        if matched.len() == 1 {
            return matched.into_iter().next().unwrap_or_default();
        }
    }

    String::new()
}

fn try_resolve_region(candidate: &str, config: &BotRuntimeConfig) -> Option<String> {
    let norm = normalize_search_text(candidate);
    if norm.is_empty() {
        return None;
    }
    for (region_id, display_name) in config.ordered_regions() {
        if region_id.eq_ignore_ascii_case(candidate)
            || normalize_search_text(&region_id) == norm
            || normalize_search_text(&display_name) == norm
        {
            return Some(region_id);
        }
    }
    None
}

fn tokenize_region_matching_value(value: &str) -> HashSet<String> {
    let norm = normalize_search_text(value);
    if norm.is_empty() {
        return HashSet::new();
    }
    norm.split([' ', '/', '.', '-', '_'])
        .filter(|t| t.chars().count() >= 3)
        .map(str::to_string)
        .collect()
}

fn normalize_address_wizard_component(value: &str, max_chars: usize) -> String {
    let trimmed = value.trim().trim_matches([',', ';', ':', '.']).trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        trimmed
            .chars()
            .take(max_chars)
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}

fn try_parse_json_object(raw_response: &str) -> Option<Value> {
    let mut normalized = raw_response.trim();
    if normalized.is_empty() {
        return None;
    }
    if normalized
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case("json"))
    {
        if let Some((_, rest)) = normalized.split_once('\n') {
            normalized = rest.trim();
        }
    }
    if let (Some(start), Some(end)) = (normalized.find('{'), normalized.rfind('}')) {
        if end > start {
            if let Some(slice) = normalized.get(start..=end) {
                normalized = slice;
            }
        }
    }
    let val: Value = serde_json::from_str(normalized).ok()?;
    val.is_object().then_some(val)
}

fn read_json_string(root: &Value, key: &str) -> Option<String> {
    let val = root.get(key)?;
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
        _ => None,
    }
}

fn read_json_bool(root: &Value, key: &str) -> Option<bool> {
    let val = root.get(key)?;
    match val {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}
