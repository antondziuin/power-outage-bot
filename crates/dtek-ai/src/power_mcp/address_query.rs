//! Bounded address fragments and catalogue choices that need no model round-trip.
use super::*;
use crate::models::AssistantAddressChoice;
use crate::regex_util::{has_control_chars, StaticRegex};
use std::sync::LazyLock;

static HOUSE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?:^|[\s,])(?:буд(?:инок)?\.?|дом|д\.|№)?\s*(?P<num>\d{1,5}(?:\s*\p{L})?(?:\s*[-/]\s*(?:к\.\s*\d+|[\p{L}\d]{1,6}))*(?:\s*(?:корп(?:ус)?|к)\.?\s*\d+)?)\s*[.!?]?$",
    )
});
static PREFIX: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)^(?:(?:додай(?:те)?|добавь(?:те)?|підключи|подключи|знайди|найди|перевір|проверь)\s+)?(?:за\s+)?(?:адрес[ау]?|адресою)\b\s*[:,-]?\s*",
    )
});
static STREET: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\b(?:вул(?:иця)?|ул(?:ица)?|просп(?:ект)?|пр-т|пров(?:улок)?|пер(?:еулок)?|бульв(?:ар)?|бул|площа|пл|шосе)\b",
    )
});
static CITY: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)^(?:м\.?\s*)?(?:київ|киев|дніпро|днепр|одеса|одесса|миколаїв|николаев|бровари|бровары|ірпінь|ирпень|буча|бориспіль|борисполь|кривий ріг|кривой рог)\b",
    )
});

fn city_prefix(text: &str) -> Option<&str> {
    CITY.captures(text)?.get(0).map(|m| m.as_str())
}

pub(super) fn unclear_correction(text: &str) -> bool {
    static FEEDBACK: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(
            r"(?i)^\s*(?:ну\s+)?(?:ти|ви|ты|вы|чому|почему|як це|как это|не так|не те|не то)\b",
        )
    });
    crate::spoken::missing_number(text)
        || (FEEDBACK.is_match(text)
            && !text.chars().any(char::is_numeric)
            && !STREET.is_match(text)
            && !AssistantReplyEvidence::is_power_status_request(text)
            && !AssistantRequestedDay::looks_like_schedule_request(text)
            && crate::spoken::source(text).is_none()
            && crate::spoken::queue(text).is_none()
            && crate::spoken::house(text).is_none())
}

fn short_street(text: &str) -> bool {
    let street = split_house(text).0;
    !CITY.is_match(street)
        && !street.contains(',')
        && (street.split_whitespace().count() == 1
            || STREET
                .captures(street)
                .and_then(|m| m.get(0))
                .is_some_and(|m| m.start() == 0))
}

pub(super) fn split_house(query: &str) -> (&str, Option<&str>) {
    if let Some(c) = HOUSE.captures(query) {
        if let (Some(m), Some(number)) = (c.get(0), c.name("num")) {
            return (
                query[..m.start()].trim_end_matches([' ', ',']),
                Some(number.as_str()),
            );
        }
    }
    (query, None)
}

/// A future "онови" must not turn a model-supplied house into the user's answer.
pub(super) fn remember_query<'a>(query: &'a str, question: &str) -> &'a str {
    let (street, number) = split_house(query);
    if number.is_some_and(|num| !evidence_helpers::mentions_building(question, num)) {
        street
    } else {
        query
    }
}

#[derive(Clone, Debug)]
pub(super) struct SearchTarget {
    query: String,
    source: String,
    settlement: Option<String>,
}
impl SearchTarget {
    fn new(query: String, source: String, settlement: Option<String>) -> Self {
        Self {
            query,
            source,
            settlement: settlement.filter(|s| !s.trim().is_empty()),
        }
    }
}

pub(super) struct Query {
    query: String,
    settlement: Option<String>,
    source: Option<String>,
    setup: bool,
    continuation: bool,
}

pub(super) fn from_fragment(
    session: &Conversation,
    question: &str,
    fragment: &str,
) -> Option<Query> {
    let mut request = parse(session, fragment)?;
    request.setup = conversation::is_subscription_request(question)
        || (request.continuation && session.pending_address_setup);
    Some(request)
}

pub(super) fn parse(session: &Conversation, question: &str) -> Option<Query> {
    let raw = question.trim();
    if let Some(target) = session.pending_streets.get(raw) {
        return Some(Query {
            query: target.query.clone(),
            source: Some(target.source.clone()),
            settlement: target.settlement.clone(),
            setup: session.pending_address_setup,
            continuation: true,
        });
    }
    if AssistantRequestedDay::multiple_group_numbers(raw)
        || AssistantRequestedDay::read_group_choice(raw).is_some()
        || AssistantRequestedDay::single_named_group(raw).is_some()
        || AssistantRequestedDay::city_group(raw).is_some()
        || AssistantReplyEvidence::asks_group_duration(raw)
    {
        return None;
    }
    let explicit = PREFIX.is_match(raw);
    let fragment = PREFIX.replace_all(raw, "");
    let fragment = fragment.trim().trim_end_matches(['?', '!', '.']);
    // Recover already persisted conversational fragments from older bot releases.
    let repaired = session
        .pending_address_query
        .as_deref()
        .and_then(|previous| {
            let (prefix, tail) = previous.rsplit_once(',')?;
            let next = address_lookup::freeform_query(tail)?;
            if address_lookup::clean_street(prefix).to_lowercase()
                == split_house(&next).0.to_lowercase()
            {
                Some(next)
            } else {
                None
            }
        });
    let pending = repaired
        .as_deref()
        .or(session.pending_address_query.as_deref());
    let setup = conversation::is_subscription_request(raw);
    let mut source = None;
    let mut settlement = None;
    let mut continuation = false;
    let correction = (pending.is_some() || session.active_address.is_some())
        .then(|| crate::spoken::house(fragment))
        .flatten();
    let fragment = correction.as_deref().unwrap_or(fragment);
    let (prefix, number) = split_house(fragment);
    let bare_house = number.is_some()
        && matches!(
            prefix.to_lowercase().as_str(),
            "" | "а" | "ні" | "нет" | "ні," | "нет,"
        );
    // A repeated street with a number replaces an unfinished street, not its town.
    let repeated = pending.and_then(|previous| {
        let next = address_lookup::freeform_query(raw)?;
        let street = split_house(&next).0;
        let prior = split_house(previous).0;
        let normalized = address_lookup::nominative_street(prior).to_lowercase();
        if !short_street(&next)
            || !normalized
                .split_whitespace()
                .last()?
                .eq(&street.to_lowercase())
        {
            return None;
        }
        if let Some(city) = city_prefix(prior) {
            return Some(format!("{city}, {next}"));
        }
        Some(next)
    });
    let query = if let Some(next) = repeated {
        continuation = true;
        next
    } else if bare_house {
        continuation = true;
        let base = if let Some(previous) = pending {
            if let Some(target) = session.pending_streets.get(previous) {
                source = Some(target.source.clone());
                settlement = target.settlement.clone();
            }
            let base = split_house(previous).0;
            if !CITY.is_match(base) && !STREET.is_match(base) {
                address_lookup::clean_street(base)
            } else {
                address_lookup::nominative_street(base)
            }
        } else {
            let active = session.active_address.as_ref()?;
            source = Some(active.source_id.clone());
            format!("{} {}", active.settlement, active.street)
                .trim()
                .to_owned()
        };
        format!("{base} {}", number?)
    } else if let Some(previous) = pending.filter(|_| !explicit && !setup) {
        let (prev_base, prev_house) = split_house(previous);
        let simple = AssistantRequestedDay::is_location_clarification(fragment)
            && fragment.split_whitespace().count() <= 5;
        let same_query = matches!(
            fragment.to_lowercase().as_str(),
            "онови"
                | "оновити"
                | "повтори"
                | "ще раз"
                | "перевір ще раз"
                | "обнови"
                | "повтори пошук"
        ) || (prev_house.is_some()
            && AssistantRequestedDay::is_day_only(fragment));
        continuation = true;
        if same_query {
            if let Some(target) = session.pending_streets.get(previous) {
                source = Some(target.source.clone());
                settlement = target.settlement.clone();
            }
            previous.to_owned()
        } else if simple && short_street(fragment) && city_prefix(prev_base).is_some() {
            // A street spelling correction, or the second step after the city.
            let city = city_prefix(prev_base)?;
            if let Some(house) = prev_house {
                format!("{city}, {fragment} {house}")
            } else {
                format!("{city}, {fragment}")
            }
        } else if simple && prev_house.is_some() {
            // Last search lacked a settlement. Keep the house at the end.
            let street = CITY.replace_all(prev_base, "");
            format!(
                "{fragment}, {} {}",
                street.trim_start_matches([',', ' ']),
                prev_house?
            )
        } else if simple && CITY.is_match(fragment) && !CITY.is_match(prev_base) {
            format!("{fragment}, {prev_base}")
        } else if simple && CITY.is_match(fragment) && STREET.is_match(prev_base) {
            format!(
                "{fragment}, {}",
                CITY.replace_all(prev_base, "")
                    .trim_start_matches([',', ' '])
            )
        } else if simple
            && !CITY.is_match(fragment)
            && !prev_base.contains(',')
            && !STREET.is_match(prev_base)
        {
            format!("{prev_base}, {fragment}")
        } else {
            let next = address_lookup::freeform_query(raw)?;
            if short_street(&next) && city_prefix(prev_base).is_some() {
                format!("{}, {next}", city_prefix(prev_base)?)
            } else if !CITY.is_match(&next)
                && prev_house.is_none()
                && !prev_base.contains(',')
                && !STREET.is_match(prev_base)
            {
                format!("{prev_base}, {next}")
            } else {
                continuation = false;
                next
            }
        }
    } else if (explicit && !fragment.chars().any(|c| c.is_ascii_digit()))
        || (STREET.is_match(fragment) && AssistantRequestedDay::is_location_clarification(fragment))
    {
        fragment.to_owned()
    } else {
        let next = address_lookup::freeform_query(
            raw.strip_prefix("а ")
                .or_else(|| raw.strip_prefix("А "))
                .unwrap_or(raw),
        )?;
        // An explicit city in the preceding turn wins even when the previous
        // address belongs to a different town under the same operator.
        if short_street(&next) {
            if let Some(last) = session
                .messages
                .iter()
                .rev()
                .find(|m| m["role"] == "user")
                .and_then(|m| m["content"].as_str())
                .filter(|s| city_prefix(s) == Some(*s))
            {
                continuation = true;
                format!("{last}, {next}")
            } else if let Some(active) = session.active_address.as_ref().filter(|active| {
                !setup
                    && !explicit
                    && STREET
                        .replace_all(&active.street, "")
                        .trim_matches([' ', '.'])
                        .to_lowercase()
                        == split_house(&next).0.to_lowercase()
            }) {
                source = Some(active.source_id.clone());
                continuation = true;
                format!("{} {next}", active.settlement).trim().to_owned()
            } else {
                next
            }
        } else {
            next
        }
    };
    if query.chars().count() > 240
        || has_control_chars(&query)
        || (!continuation
            && !explicit
            && !STREET.is_match(&query)
            && split_house(&query).1.is_none())
    {
        return None;
    }
    Some(Query {
        query,
        source,
        settlement,
        setup: setup || (continuation && session.pending_address_setup),
        continuation,
    })
}

/// Only use owned subscriptions for geographic hints. Do not pass their
/// buildings, labels or subscription IDs to the model.
fn saved_places(query: &str, hints: &[AssistantAddressCandidate]) -> Vec<(String, String)> {
    let base = split_house(query).0;
    if base.contains(',') || CITY.is_match(base) || base.to_lowercase().contains("обл") {
        return Vec::new();
    }
    let street_key = |s: &str| {
        STREET
            .replace_all(s, " ")
            .to_lowercase()
            .split_whitespace()
            .map(|w| w.trim_matches(['.', ',']))
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let key = street_key(base);
    if key.is_empty() {
        return Vec::new();
    }
    let mut places = Vec::new();
    let mut matching = Vec::new();
    for hint in hints {
        if !REGION_CHOICES.iter().any(|(id, _)| *id == hint.source_id)
            || has_control_chars(&hint.settlement)
            || hint.settlement.chars().count() > 100
            || (hint.settlement.is_empty() && hint.source_id != "dtek-kyiv")
        {
            continue;
        }
        let pair = (hint.source_id.clone(), hint.settlement.clone());
        if !places.contains(&pair) {
            places.push(pair.clone());
        }
        if street_key(&hint.street) == key && !matching.contains(&pair) {
            matching.push(pair);
        }
    }
    if !matching.is_empty() {
        matching
    } else if short_street(query)
        || (STREET.is_match(base) && address_lookup::first_place(query).is_none())
    {
        places
    } else {
        Vec::new()
    }
}

fn place_prompt(
    session: &mut Conversation,
    turn: &TurnContext<'_>,
    query: &str,
    places: Vec<(String, String)>,
) -> AssistantAddressReply {
    let mut prompt = format!("Де шукати «{query}»?");
    let mut options = Vec::new();
    for (source, town) in places.into_iter().take(6) {
        let Some((_, region)) = REGION_CHOICES.iter().find(|(id, _)| *id == source) else {
            continue;
        };
        let label = if town.is_empty() {
            region.to_string()
        } else {
            format!("{town} ({region})")
        };
        let scoped = if town.is_empty() {
            query.to_owned()
        } else {
            format!("{town}, {query}")
        };
        let follow_up = format!("Адреса: {query} ({label})");
        session.pending_streets.insert(
            follow_up.clone(),
            SearchTarget::new(scoped, source, Some(town)),
        );
        prompt.push_str(&format!("\n{}. {label}", options.len() + 1));
        options.push(AssistantAddressChoice {
            label,
            follow_up: Some(follow_up),
            address: None,
        });
    }
    prompt.push_str("\n\nОберіть варіант або напишіть інший населений пункт.");
    session.clarification_reply(
        turn,
        (prompt.clone(), AssistantAddressChoices { prompt, options }),
    )
}

pub(super) async fn resolve(
    session: &mut Conversation,
    turn: &TurnContext<'_>,
    mcp: &mut McpConnection,
    request: Query,
    budget: usize,
    tools: &HashMap<String, Value>,
    flags: &IntentFlags,
) -> Result<AssistantAddressReply, AssistantError> {
    let Query {
        query,
        mut source,
        mut settlement,
        setup,
        continuation,
    } = request;
    session.active_address = None;
    session.address_candidates.clear();
    session.address_origin = true;
    session.selected_group = None;
    session.pending_group = None;
    session.owned_subscription_id = None;
    session.pending_address_query = (!query.is_empty()).then(|| query.clone());
    session.pending_address_setup = setup;
    session.pending_streets.clear();
    if !continuation && !AssistantRequestedDay::has_explicit_day(&turn.request.question) {
        session.requested_day = None;
    } else if continuation && !AssistantRequestedDay::has_explicit_day(&turn.request.question) {
        session.requested_day = flags.previous_day.or(session.requested_day);
        session.power_status_intent |= flags.previous_power_intent;
        session.schedule_intent |= flags.previous_schedule_intent;
    }
    if query.is_empty() {
        return Ok(
            session.ask_for_detail(turn, "Вкажіть населений пункт, вулицю та номер будинку.")
        );
    }
    if split_house(&query).1.is_none() {
        if let Some(source) = source {
            session.pending_streets.insert(
                query.clone(),
                SearchTarget::new(query.clone(), source, settlement),
            );
        }
        let text = if query.contains(',')
            || STREET.is_match(&query)
            || query.split_whitespace().count() > 1 && CITY.is_match(&query)
        {
            format!("{query}. Вкажіть номер будинку.")
        } else if CITY.is_match(&query) {
            format!("{query}. Вкажіть вулицю та номер будинку.")
        } else {
            format!("{query}. Вкажіть решту адреси й номер будинку.")
        };
        return Ok(session.ask_for_detail(turn, text));
    }
    if source.is_none() {
        source = address_lookup::first_place(&query)
            .and_then(address_lookup::known_source)
            .map(str::to_owned);
    }
    // A town from a different subscription is not evidence for this house.
    let broad = source.is_none()
        && settlement.is_none()
        && short_street(&query)
        && turn.request.warm_street.is_some()
        && budget > REGION_CHOICES.len();
    if source.is_none() && !broad {
        let mut places = saved_places(&query, &turn.request.address_hints);
        if places.len() > 1 {
            return Ok(place_prompt(session, turn, &query, places));
        }
        if let Some((id, town)) = places.pop() {
            source = Some(id);
            settlement = (!town.is_empty()).then_some(town);
        }
    }
    if let Some(id) = source.as_ref() {
        session.pending_streets.insert(
            query.clone(),
            SearchTarget::new(query.clone(), id.clone(), settlement.clone()),
        );
    }
    let deadline = &turn.deadline;
    let regional = if let Some(warmer) = turn.request.warm_street.as_deref().filter(|_| broad) {
        super::house_verification::regional_search(mcp, warmer, &query, deadline).await?
    } else {
        None
    };
    let spent = if broad { REGION_CHOICES.len() } else { 0 };
    let (mut result, mut calls) = if let Some(result) = regional {
        (result, REGION_CHOICES.len())
    } else {
        let (fallback, used) = address_lookup::search(
            mcp,
            &query,
            source.as_deref(),
            settlement.as_deref(),
            deadline,
            budget - spent,
            tools.contains_key("resolve_location"),
        )
        .await?;
        (fallback, spent + used)
    };
    let mut args = json!({"query": query, "limit": 5});
    if let Some(source) = source {
        args["source_id"] = json!(source);
    }
    if let Some(town) = &settlement {
        args["settlement"] = json!(town);
    }
    for delay in [400, 900] {
        if calls >= budget || !should_retry_transient_read("search_addresses", &result) {
            break;
        }
        tokio::select! {
            biased;
            () = deadline.cancelled() => return Err(AssistantError::Cancelled),
            () = tokio::time::sleep(Duration::from_millis(delay)) => {}
        }
        let (retry, used) = address_lookup::search(
            mcp,
            &query,
            args["source_id"].as_str(),
            settlement.as_deref(),
            deadline,
            budget - calls,
            tools.contains_key("resolve_location"),
        )
        .await?;
        calls += used;
        result = retry;
    }
    if let Some(warmer) = &turn.request.warm_street {
        result =
            warm_catalog_street_if_needed(mcp, &args, result, warmer.as_ref(), deadline).await?;
        result = address_lookup::verify_house(result, warmer.as_ref(), &query, deadline).await?;
    }
    let candidate = remember_address_candidates(session, "search_addresses", &args, &result)
        .filter(|c| evidence_helpers::mentions_building(&query, &c.building));
    let Some(candidate) = candidate else {
        if let Some(reply) = catalogue_reply(
            session,
            turn,
            &result,
            &query,
            args["source_id"].is_string(),
        ) {
            return Ok(reply);
        }
        if let Some(choices) = build_address_suggestions(session, &result) {
            return Ok(session.clarification_reply(turn, choices));
        }
        let text = try_build_address_lookup_reply(&result).unwrap_or_else(||
            "Уточніть населений пункт, вулицю та номер будинку. Не вдалося підтвердити точну адресу.".to_owned());
        return Ok(session.ask_for_detail(turn, text));
    };
    session.active_address = Some(candidate.clone());
    session.pending_streets.clear();
    session.pending_address_query = None;
    session.pending_address_setup = false;
    remember_verified_address_source(session, "search_addresses", &result, Some(&candidate));
    let mut evidence = Vec::new();
    remember_schedule_evidence(
        &mut evidence,
        "search_addresses",
        &args,
        &result,
        Some(&candidate),
    );
    if !setup
        && tools.contains_key("address_preview")
        && calls < budget
        && !evidence.iter().any(|r| r.verified)
    {
        let args = json!(candidate);
        let preview = mcp.call("address_preview", &args, deadline).await?;
        remember_schedule_evidence(
            &mut evidence,
            "address_preview",
            &args,
            &preview,
            Some(&candidate),
        );
    }
    Ok(confirmed_reply(session, turn, candidate, &evidence, setup))
}

/// A tapped address label contains no question. Use the same verified data
/// as a direct lookup, preserving the requested date, status or setup intent.
pub(super) fn confirmed_reply(
    session: &mut Conversation,
    turn: &TurnContext<'_>,
    candidate: AssistantAddressCandidate,
    evidence: &[ScheduleEvidence],
    setup: bool,
) -> AssistantAddressReply {
    let text = if setup {
        address_setup_text(&candidate, evidence)
    } else if session.power_status_intent {
        try_verified_power_status_reply(
            evidence,
            Some(&candidate),
            None,
            false,
            false,
            turn.now,
            session.power_focus,
        )
        .unwrap_or_else(|| "Не вдалося підтвердити стан відключення для цієї адреси.".to_owned())
    } else {
        let day = *session.requested_day.get_or_insert_with(|| {
            AssistantRequestedDay::new(turn.now.with_timezone(&Kyiv).date_naive())
        });
        session.schedule_intent = true;
        try_verified_schedule_reply(
            evidence,
            Some(&candidate),
            None,
            false,
            false,
            day,
            turn.now,
        )
        .unwrap_or_else(|| "Не вдалося підтвердити графік для цієї адреси.".to_owned())
    };
    session.record_exchange(&turn.request.question, &text, turn.options);
    AssistantAddressReply {
        address: Some(candidate),
        choices: None,
        group: None,
        text,
        clear_previous_actions: true,
    }
}

/// A street catalogue entry is not a confirmed building. A selection runs the
/// same verified search again and never directly offers a subscription.
pub(super) fn catalogue_reply(
    session: &mut Conversation,
    turn: &TurnContext<'_>,
    result: &Value,
    question: &str,
    scoped: bool,
) -> Option<AssistantAddressReply> {
    if !scoped && result["structuredContent"]["reason"] == "read_limit" && !CITY.is_match(question)
    {
        let regions = REGION_CHOICES
            .iter()
            .map(|(id, _)| (id.to_string(), String::new()))
            .collect();
        return Some(place_prompt(session, turn, question, regions));
    }
    let data = try_tool_data(result)?;
    let matches = data["matches"].as_array()?;
    if !matches.is_empty()
        && matches
            .iter()
            .all(|m| m.get("building").is_none() && m.get("street").is_none())
    {
        let mut scoped = HashMap::new();
        let choices = evidence_helpers::build_location_choices_with_sources(
            session,
            result,
            question,
            |follow_up, source, town| {
                scoped.insert(
                    follow_up.to_owned(),
                    SearchTarget::new(
                        question.to_owned(),
                        source.to_owned(),
                        town.map(str::to_owned),
                    ),
                );
            },
        )?;
        session.pending_streets = scoped;
        return Some(session.clarification_reply(turn, choices));
    }
    if data["lookup_status"] == "unavailable" {
        return None;
    }
    let rows = data["catalog_streets"].as_array()?;
    let selection = !matches.is_empty()
        || rows.len() > 1
        || data["has_more"] == true
        || data["lookup_status"] == "needs_selection";
    let mut options = if matches.is_empty() {
        Vec::new()
    } else {
        build_address_suggestions(session, result)?.1.options
    };
    if rows.is_empty() {
        return None;
    }
    for row in rows.iter().take(10_usize.saturating_sub(options.len())) {
        let (source_id, settlement, street) = evidence_helpers::read_street(row)?;
        let house = row["requested_building"]
            .as_str()
            .filter(|s| !s.is_empty() && evidence_helpers::mentions_building(question, s));
        let region = REGION_CHOICES
            .iter()
            .find(|(id, _)| *id == source_id)
            .map(|(_, name)| *name)
            .or_else(|| session.source_catalogue.get(&source_id).map(String::as_str))
            .unwrap_or("");
        let place = if settlement.is_empty() {
            region
        } else {
            &settlement
        };
        let mut label = [place, street.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if !selection && row["match_kind"] == "exact_street" {
            if house.is_none() && split_house(question).1.is_none() {
                session.pending_address_query = Some(label.clone());
                session.pending_streets.insert(
                    label.clone(),
                    SearchTarget::new(label.clone(), source_id, Some(settlement)),
                );
                return Some(
                    session.ask_for_detail(turn, format!("{label}. Вкажіть номер будинку.")),
                );
            }
            if let Some(n) = house.or_else(|| split_house(question).1) {
                let key = format!("{label} {n}");
                session.pending_address_query = Some(key.clone());
                session.pending_streets.insert(
                    key.clone(),
                    SearchTarget::new(key, source_id, Some(settlement)),
                );
                let message = match data["reason"].as_str(){
                    Some("house_not_in_catalogue") => format!("{label}. У довіднику оператора не знайшов будинку № {n}. Якщо є літера або корпус, надішліть повний номер."),
                    Some("house_not_in_subscribed_cache") => format!("{label}, {n}. Поки немає підтверджених даних для цього будинку. Щоб перевірити інший, надішліть лише його номер."),
                    _=>return None,
                };
                return Some(session.ask_for_detail(turn, message));
            }
            return None;
        }
        if !matches!(
            row["match_kind"].as_str(),
            Some("exact_street" | "suggested_street")
        ) {
            continue;
        }
        if let Some(house) = house {
            label.push_str(&format!(", {house}"));
        }
        if label.chars().count() > 220 {
            continue;
        }
        let prefix = if session.pending_address_setup {
            "Додай адресу"
        } else {
            "Адреса"
        };
        let query = label.clone();
        if !region.is_empty() && !settlement.is_empty() {
            label.push_str(&format!(" ({region})"));
        }
        let follow_up = format!("{prefix}: {label}");
        session.pending_streets.insert(
            follow_up.clone(),
            SearchTarget::new(query, source_id, Some(settlement)),
        );
        options.push(AssistantAddressChoice {
            label,
            follow_up: Some(follow_up),
            address: None,
        });
    }
    if options.is_empty() {
        return None;
    }
    let prompt = if !matches.is_empty() {
        "Оберіть потрібну адресу або вулицю. Я перевірю будинок."
    } else if options.len() == 1 {
        "Ви мали на увазі цю вулицю?"
    } else {
        "Оберіть потрібну вулицю або уточніть населений пункт."
    }
    .to_owned();
    let mut text = prompt.clone();
    for (index, item) in options.iter().enumerate() {
        text.push_str(&format!("\n{}. {}", index + 1, item.label));
    }
    Some(session.clarification_reply(turn, (text, AssistantAddressChoices { prompt, options })))
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    fn spoken_house_replaces_only_the_number() {
        let mut session = Conversation::new(Utc::now());
        let key = "Київ, вул. Миру 13".to_string();
        session.pending_address_query = Some(key.clone());
        session.pending_streets.insert(
            key.clone(),
            SearchTarget::new(key, "dtek-kyiv".into(), Some("Київ".into())),
        );
        for q in [
            "Ну як це немає? Дом номер один.",
            "Одін.",
            "Будинок один",
            "дом номер 1",
            "1",
        ] {
            let parsed = parse(&session, q).unwrap();
            assert_eq!(parsed.query, "Київ, вул. Миру 1", "{q}");
            assert_eq!(parsed.source.as_deref(), Some("dtek-kyiv"));
            assert_eq!(parsed.settlement.as_deref(), Some("Київ"));
        }
        for q in [
            "Інша вулиця будинок 2",
            "Шевченка будинок 1",
            "третя група",
            "2026-12-13",
            "номер 1 або 2",
            "1.2",
        ] {
            assert!(crate::spoken::house(q).is_none(), "{q}");
        }
    }
    #[test]
    fn repeated_locative_street_replaces_a_stale_dialog_fragment() {
        let mut session = Conversation::new(Utc::now());
        for pending in [
            "ну на вишняківській",
            "ну на вишняківській, включать світло на вишняківській 13б",
        ] {
            session.pending_address_query = Some(pending.into());
            let q = parse(&session, "коли включать світло на вишняківській 13б?").unwrap();
            assert_eq!(q.query, "вишняківська 13б");
        }
        session.pending_address_query = Some("ну на вишняківській".into());
        assert_eq!(parse(&session, "13б").unwrap().query, "вишняківська 13б");
    }

    #[test]
    fn embedded_address_uses_original_intent_and_local_context() {
        let mut session = Conversation::new(Utc::now());
        session
            .messages
            .push(json!({"role":"user","content":"Ірпінь"}));
        let question = "підкажи будь ласка Миру 61/А коли планують вимикати?";
        assert!(parse(&session, question).is_none());
        let q = from_fragment(&session, question, "Миру 61/А").unwrap();
        assert_eq!(q.query, "Ірпінь, Миру 61/А");
        assert!(!q.setup);
        assert!(
            from_fragment(&session, "додай Миру 61/А до моїх підписок", "Миру 61/А")
                .unwrap()
                .setup
        );
    }

    #[test]
    fn previous_explicit_town_beats_an_active_address_in_the_same_region() {
        let mut session = Conversation::new(Utc::now());
        session.active_address = Some(AssistantAddressCandidate {
            source_id: "dtek-kyiv-oblast".into(),
            settlement: "м. Бровари".into(),
            street: "вул. Миру".into(),
            building: "3".into(),
        });
        session
            .messages
            .push(json!({"role":"user","content":"Ірпінь"}));
        for q in ["Миру 12", "Додай адресу Миру 12"] {
            let request = parse(&session, q).unwrap();
            assert_eq!(request.query, "Ірпінь, Миру 12");
        }
    }

    #[test]
    fn retries_and_house_correction_keep_the_chosen_town() {
        let mut session = Conversation::new(Utc::now());
        session.pending_address_query = Some("Миру 5".to_owned());
        session.pending_streets.insert(
            "Миру 5".to_owned(),
            SearchTarget::new(
                "Миру 5".to_owned(),
                "dtek-kyiv-oblast".to_owned(),
                Some("м. Ірпінь".to_owned()),
            ),
        );
        for (q, expected) in [("онови", "Миру 5"), ("а 7?", "Миру 7")] {
            let request = parse(&session, q).unwrap();
            assert_eq!(request.query, expected);
            assert_eq!(request.source.as_deref(), Some("dtek-kyiv-oblast"));
            assert_eq!(request.settlement.as_deref(), Some("м. Ірпінь"));
        }
        assert!(!evidence_helpers::mentions_building(
            "вул. 8 Березня 15А покажи графік",
            "8"
        ));
    }
}
