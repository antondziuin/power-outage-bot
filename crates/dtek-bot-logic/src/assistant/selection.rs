//! Keep only the expected type of a short reply, never a second copy of the address.
use chrono::{DateTime, Duration, Utc};
use dtek_core::models::{AssistantAddressChoice, AssistantAddressChoices};

use crate::parsing::{contains_cyrillic, is_house_like_input, strip_house_prefix};

pub(super) struct AddressPrompt {
    pub(super) expires: DateTime<Utc>,
    building: bool,
    place: bool,
    choices: bool,
}

impl AddressPrompt {
    pub(super) fn from_reply(
        text: &str,
        options: Option<&AssistantAddressChoices>,
    ) -> Option<Self> {
        let choices = options.is_some_and(|list| !list.options.is_empty());
        let addresses = options.is_some_and(|list| {
            list.options.iter().any(|o| {
                o.address.is_some()
                    || o.follow_up
                        .as_deref()
                        .is_some_and(|q| q.starts_with("Адреса:") || q.starts_with("Додай адресу:"))
            })
        });
        let text = options.map_or(text, |list| &list.prompt).to_lowercase();
        let asks = ["уточніть", "напишіть", "вкажіть", "назвіть"]
            .iter()
            .any(|word| text.contains(word));
        let building = addresses || (asks && (text.contains("будин") || text.contains("адрес")));
        let place = addresses
            || (asks
                && ["вулиц", "міст", "населен", "област", "адрес"]
                    .iter()
                    .any(|word| text.contains(word)));
        (building || place || choices).then(|| Self {
            expires: Utc::now() + Duration::minutes(5),
            building,
            place,
            choices,
        })
    }

    fn accepts(&self, text: &str) -> bool {
        if self.building && house_number(text).is_some() {
            return true;
        }
        if !self.place {
            return false;
        }
        let street = text
            .rsplit_once([' ', ','])
            .filter(|(_, n)| house_number(n).is_some())
            .map_or(text, |(name, _)| name);
        place_fragment(&street.to_lowercase())
    }
}

pub(super) fn place_fragment(lower: &str) -> bool {
    contains_cyrillic(lower)
        && (3..=80).contains(&lower.chars().count())
        && lower.split_whitespace().count() <= 6
        && !lower.contains(['?', '!'])
        && dtek_ai::AssistantRequestedDay::is_location_clarification(&lower.replace(',', " "))
        && !matches!(
            lower,
            "дякую" | "привіт" | "скасувати" | "назад" | "меню" | "стоп" | "так"
        )
}

fn house_number(text: &str) -> Option<String> {
    let mut number = strip_house_prefix(text.trim_start_matches("будинок ")).to_lowercase();
    number.retain(|c| !c.is_whitespace());
    if let Some((n, suffix)) = number.split_once('-') {
        if !suffix.is_empty() && suffix.chars().all(char::is_alphabetic) {
            number = format!("{n}{suffix}");
        }
    }
    (number.chars().filter(char::is_ascii_digit).count() <= 4 && is_house_like_input(&number))
        .then_some(number)
}

enum Selection {
    Pick(usize),
    Clarify,
    Other,
}

fn selection(text: &str, choices: &[AssistantAddressChoice]) -> Selection {
    let lower = text.trim_end_matches('.').to_lowercase();
    let ordinal = lower.strip_suffix(" варіант").unwrap_or(&lower);
    let value = ordinal
        .strip_prefix("варіант ")
        .unwrap_or(ordinal)
        .trim_start_matches('№')
        .trim();
    let number: Option<usize> = match value {
        "перший" | "перша" | "першу" => Some(1),
        "другий" | "друга" | "другу" => Some(2),
        "третій" | "третя" | "третю" => Some(3),
        _ if value.len() <= 2 && value.chars().all(|c| c.is_ascii_digit()) => value.parse().ok(),
        _ => None,
    };
    let index = number
        .and_then(|n| n.checked_sub(1))
        .filter(|i| *i < choices.len());
    // A bare number can mean either a row or a building. Never silently
    // choose a different street when the two interpretations disagree.
    if lower == value {
        if let Some(building) = house_number(value) {
            let mut matches = choices.iter().enumerate().filter_map(|(i, c)| {
                let candidate = c.address.as_ref()?;
                (house_number(&candidate.building)? == building).then_some(i)
            });
            if let Some(i) = matches.next() {
                if matches.next().is_some() || index.is_some_and(|j| i != j) {
                    return Selection::Clarify;
                }
                return Selection::Pick(i);
            }
        }
    }
    match index {
        Some(i) => Selection::Pick(i),
        None if lower != value && number.is_some() => Selection::Clarify,
        None => Selection::Other,
    }
}

pub(super) enum Detail {
    Answered,
    Forward,
    Other,
}

pub(super) async fn route_detail(
    ctx: super::AssistantContext<'_>,
    user_id: i64,
    text: &str,
) -> crate::error::BotResult<Detail> {
    let pending = ctx.assistant.borrow_mut().pending_detail.remove(&user_id);
    let Some(prompt) = pending.filter(|p| p.expires > Utc::now()) else {
        return Ok(Detail::Other);
    };
    if ctx
        .state
        .borrow()
        .persistent
        .setup_sessions
        .contains_key(&user_id.to_string())
    {
        return Ok(Detail::Other);
    }
    let result = if prompt.accepts(text) {
        Detail::Forward
    } else {
        Detail::Other
    };
    if !prompt.choices {
        return Ok(result);
    }
    let current = ctx
        .assistant
        .borrow()
        .choice_proposals
        .get(&user_id)
        .cloned();
    let Some(p) = current
        .filter(|p| p.chat_id == user_id && p.message_id > 0 && p.expires_at_utc > Utc::now())
    else {
        return Ok(Detail::Other);
    };
    match selection(text, &p.choices) {
        Selection::Pick(i) => {
            super::proposals::resolve_choice(ctx, user_id, &p, &p.choices[i]).await?;
        }
        Selection::Clarify => {
            ctx.assistant
                .borrow_mut()
                .pending_detail
                .insert(user_id, prompt);
            super::send_private_text_safe(
                ctx.ports,
                ctx.config,
                user_id,
                "Натисніть потрібну кнопку або напишіть номер зі списку, наприклад «варіант 1».",
            )
            .await?;
        }
        Selection::Other => return Ok(result),
    }
    Ok(Detail::Answered)
}
