//! Evidence verification, address candidate/suggestion/lookup builders, verified source
//! catalogue tracking, and canonical group selection helpers for `PowerMcpAssistantClient`.
//!
//! Ported from:
//! - `PowerMcpAssistantClient.AddressLookup.cs`
//! - `PowerMcpAssistantClient.VerifiedSourceCatalogue.cs`
//! - `PowerMcpAssistantClient.PowerStatus.cs`
//! - Evidence/candidate/group verification methods in `PowerMcpAssistantClient.cs`

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::evidence::AssistantReplyEvidence;
use crate::models::{
    AssistantAddressCandidate, AssistantAddressChoice, AssistantAddressChoices,
    AssistantGroupCandidate,
};
use crate::regex_util::{has_control_chars, truncate_chars};
use crate::requested_day::AssistantRequestedDay;

use super::{Conversation, SelectedSource};

#[derive(Debug, Clone)]
pub(crate) struct ScheduleEvidence {
    pub(crate) tool: String,
    pub(crate) data: Value,
    pub(crate) address: Option<AssistantAddressCandidate>,
    pub(crate) group: Option<AssistantGroupCandidate>,
    pub(crate) verified: bool,
}

/// Extracts the structured JSON object payload from a non-error MCP tool result.
pub(crate) fn try_tool_data(result: &Value) -> Option<Value> {
    let obj = result.as_object()?;
    if obj.get("isError").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(sc) = obj.get("structuredContent") {
        return sc.is_object().then(|| sc.clone());
    }
    let content = obj.get("content").and_then(Value::as_array)?;
    if content.len() != 1 {
        return None;
    }
    let text = content.first()?.get("text").and_then(Value::as_str)?;
    let parsed: Value = serde_json::from_str(text).ok()?;
    parsed.is_object().then_some(parsed)
}

/// Builds a deterministic Ukrainian reply for typed `lookup_status` outcomes
/// (`pending`, `unavailable`, `not_found`). Note `unavailable` intentionally carries
/// `isError: true` alongside a safe typed `structuredContent`.
pub(crate) fn try_build_address_lookup_reply(result: &Value) -> Option<String> {
    let obj = result.as_object()?;
    let data = if let Some(sc) = obj.get("structuredContent").filter(|v| v.is_object()) {
        sc.clone()
    } else {
        try_tool_data(result)?
    };
    let status = data.get("lookup_status").and_then(Value::as_str)?;
    match status {
        "pending" => Some(
            "Дані для перевірки цієї адреси ще завантажуються. Повторно вводити адресу не потрібно. Спробуйте оновити приблизно за хвилину."
                .to_owned(),
        ),
        "unavailable" => Some(
            "Зараз не вдалося перевірити адресу. Це не означає, що її немає. Повторно вводити адресу не потрібно — спробуйте оновити пізніше."
                .to_owned(),
        ),
        "not_found" => {
            let fields: HashSet<&str> = data
                .get("clarification_fields")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut required: Vec<&str> = Vec::new();
            if fields.contains("source") {
                required.push("область або місто");
            }
            if fields.contains("settlement") && !fields.contains("source") {
                required.push("населений пункт");
            }
            if fields.contains("street") {
                required.push("назву вулиці");
            }
            if fields.contains("building") {
                required.push("номер будинку");
            }
            if !required.is_empty() {
                Some(format!("Для пошуку уточніть {}.", required.join(", ")))
            } else {
                Some(
                    "Не знайшов точного збігу адреси. Перевірте написання вулиці й номера будинку або оберіть адресу через налаштування бота."
                        .to_owned(),
                )
            }
        }
        _ => None,
    }
}

pub(super) fn read_street(data: &Value) -> Option<(String, String, String)> {
    let obj = data.as_object()?;
    let field = |name: &str, max: usize, allow_empty: bool| -> Option<String> {
        let s = obj.get(name)?.as_str()?;
        if s.chars().count() > max || (!allow_empty && s.trim().is_empty()) || has_control_chars(s)
        {
            return None;
        }
        Some(s.to_owned())
    };
    let source_id = field("source_id", 64, false)?;
    let settlement = field("settlement", 512, true)?;
    let street = field("street", 512, !settlement.trim().is_empty())?;
    Some((source_id, settlement, street))
}

pub(crate) fn read_address_candidate(data: &Value) -> Option<AssistantAddressCandidate> {
    let (source_id, settlement, street) = read_street(data)?;
    let building = data
        .get("building")?
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 512 && !has_control_chars(s))?
        .to_owned();
    Some(AssistantAddressCandidate {
        source_id,
        settlement,
        street,
        building,
    })
}

pub fn mentions_building(question: &str, building: &str) -> bool {
    static BUILDING: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b[0-9]+(?:\s*\p{L}\b)?(?:\s*[-/]\s*(?:к\.\s*\d+|[0-9\p{L}]+))*(?:\s*(?:корп(?:ус)?|к)\.?\s*\d+)?\b").ok()
    });
    let normalize = |s: &str| {
        let compact: String = s
            .to_lowercase()
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| match c {
                'a' => 'а',
                'b' => 'в',
                'c' => 'с',
                'e' => 'е',
                'i' => 'і',
                'k' => 'к',
                'm' => 'м',
                'o' => 'о',
                'p' => 'р',
                't' => 'т',
                'x' => 'х',
                '-' => '/',
                other => other,
            })
            .collect();
        let compact = compact
            .replace("корпус", "к")
            .replace("корп", "к")
            .replace("к.", "к");
        // Keep numeric separators significant, e.g. 15/1 is a different house from 151.
        if let Some((num, suffix)) = compact.split_once('/') {
            if suffix.starts_with(char::is_alphabetic) {
                return format!("{num}{suffix}");
            }
        }
        compact
    };
    // Prefer the final house in an address over e.g. the 8 in "вул. 8 Березня".
    let parsed = super::address_lookup::freeform_query(question);
    if let Some(number) = super::address_query::split_house(parsed.as_deref().unwrap_or(question)).1
    {
        return normalize(number) == normalize(building);
    }
    let expected = normalize(building);
    BUILDING.as_ref().is_some_and(|re| {
        re.find_iter(question)
            .any(|m| normalize(m.as_str()) == expected)
    })
}

pub(crate) fn remember_address_candidates(
    session: &mut Conversation,
    tool: &str,
    arguments: &Value,
    result: &Value,
) -> Option<AssistantAddressCandidate> {
    session.address_candidates.clear();
    let data = try_tool_data(result)?;
    if matches!(
        data.get("lookup_status").and_then(Value::as_str),
        Some("pending" | "unavailable" | "not_found")
    ) {
        return None;
    }
    if tool == "address_preview" {
        let candidate = read_address_candidate(&data)?;
        if Some(&candidate) != read_address_candidate(arguments).as_ref()
            || !state_address_matches(&data, &candidate)
            || data.get("ambiguous").and_then(Value::as_bool) == Some(true)
            || data.get("lookup_status").and_then(Value::as_str) == Some("needs_selection")
        {
            return None;
        }
        session.address_candidates.push(candidate.clone());
        return Some(candidate);
    }
    let matches = data.get("matches").and_then(Value::as_array)?;
    for m in matches.iter().take(10) {
        if let Some(c) = read_address_candidate(m) {
            if arguments
                .get("source_id")
                .and_then(Value::as_str)
                .is_some_and(|id| id != c.source_id)
                || m.get("preview")
                    .is_some_and(|p| !state_address_matches(p, &c))
            {
                session.address_candidates.clear();
                return None;
            }
            session.address_candidates.push(c);
        }
    }
    if matches.len() != 1
        || data["catalog_streets"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
        || data.get("lookup_status").and_then(Value::as_str) == Some("needs_selection")
        || session.address_candidates.len() != 1
        || data.get("ambiguous").and_then(Value::as_bool) != Some(false)
        || data.get("has_more").and_then(Value::as_bool) != Some(false)
        || matches
            .first()
            .and_then(|m| m.get("match_kind"))
            .and_then(Value::as_str)
            != Some("exact_normalized")
    {
        return None;
    }
    session.address_candidates.first().cloned()
}

pub(crate) fn build_address_suggestions(
    session: &Conversation,
    result: &Value,
) -> Option<(String, AssistantAddressChoices)> {
    if session.address_candidates.is_empty() {
        return None;
    }
    let data = try_tool_data(result)?;
    let matches = data.get("matches").and_then(Value::as_array)?;
    let shown: Vec<&Value> = matches
        .iter()
        .take(10)
        .filter(|m| read_address_candidate(m).is_some())
        .collect();

    let field_text = |node: &Value, name: &str| -> Option<String> {
        let s = node.get(name)?.as_str()?;
        if s.trim().is_empty() || s.chars().count() > 512 || has_control_chars(s) {
            return None;
        }
        Some(s.trim().to_owned())
    };

    let has_exact = shown
        .iter()
        .any(|m| m.get("match_kind").and_then(Value::as_str) == Some("exact_normalized"));
    if shown.len() != session.address_candidates.len()
        || shown.iter().any(|m| {
            !matches!(
                m.get("match_kind").and_then(Value::as_str),
                Some("exact_normalized" | "suggestion")
            )
        })
    {
        return None;
    }

    let source_for = |idx: usize| -> Option<String> {
        let m = shown.get(idx)?;
        field_text(m, "source_label").or_else(|| {
            session
                .address_candidates
                .get(idx)
                .and_then(|c| session.source_catalogue.get(&c.source_id))
                .cloned()
        })
    };

    let mut distinct_sources: Vec<Option<String>> = Vec::new();
    for i in 0..shown.len() {
        let s = source_for(i);
        if !distinct_sources.contains(&s) {
            distinct_sources.push(s);
        }
    }
    let common_source = match distinct_sources.as_slice() {
        [Some(single)] => format!(" ({single})"),
        _ => String::new(),
    };
    let more = if data.get("has_more").and_then(Value::as_bool) == Some(true) {
        "\nЄ й інші варіанти; можна уточнити населений пункт або вулицю."
    } else {
        ""
    };

    let mut choices: Vec<AssistantAddressChoice> = Vec::with_capacity(shown.len());
    let mut text = if has_exact {
        format!("Уточніть адресу{common_source}.")
    } else {
        format!("Точного збігу не знайшов. Схожі адреси{common_source}:")
    };
    for (i, m) in shown.iter().enumerate() {
        let Some(candidate) = session.address_candidates.get(i) else {
            break;
        };
        let mut label = field_text(m, "address_label").unwrap_or_else(|| {
            let mut parts: Vec<String> = Vec::new();
            if !candidate.settlement.trim().is_empty() {
                parts.push(candidate.settlement.clone());
            }
            if !candidate.street.trim().is_empty() {
                parts.push(candidate.street.clone());
            }
            parts.push(format!("буд. {}", candidate.building));
            parts.join(", ")
        });
        if common_source.is_empty() {
            if let Some(src) = source_for(i) {
                label.push_str(&format!(" ({src})"));
            }
        }
        choices.push(AssistantAddressChoice {
            address: Some(candidate.clone()),
            label: label.clone(),
            follow_up: None,
        });
        text.push_str(&format!("\n{}. {label}", i + 1));
    }
    text.push_str(more);
    text.push_str("\n\nНапишіть номер потрібної адреси, і я перевірю її графік.");

    let prompt = if has_exact {
        format!(
            "Оберіть потрібну адресу{common_source}. Перевірте тип вулиці й номер будинку.{more}"
        )
    } else if choices.len() == 1 {
        format!(
            "Точного збігу не знайшов. Схожа адреса{common_source} — натисніть її, і я перевірю графік.{more}"
        )
    } else {
        format!(
            "Точного збігу не знайшов. Схожі адреси{common_source} — оберіть потрібну, і я перевірю її графік.{more}"
        )
    };

    Some((
        text,
        AssistantAddressChoices {
            prompt,
            options: choices,
        },
    ))
}

/// Public regions supported by the assistant, in Telegram display order.
/// IDs are matched against enabled catalogue entries before any schedule is read.
pub(super) const REGION_CHOICES: [(&str, &str); 6] = [
    ("dtek-kyiv", "Київ"),
    ("dtek-kyiv-oblast", "Київська область"),
    ("dtek-dnipro", "Дніпро та Дніпропетровська область"),
    ("dtek-odesa", "Одеса та Одеська область"),
    ("dtek-donetsk", "Донецька область"),
    ("mykolaiv", "Миколаїв та Миколаївська область"),
];

/// Builds clarification buttons when `resolve_location` found the same settlement in several
/// regions or sources (`needs_selection`). Clicking re-asks the assistant with the original
/// question plus the chosen location.
pub(crate) fn build_location_choices(
    session: &Conversation,
    result: &Value,
    question: &str,
) -> Option<(String, AssistantAddressChoices)> {
    build_location_choices_with_sources(session, result, question, |_, _, _| {})
}

pub(super) fn build_location_choices_with_sources(
    session: &Conversation,
    result: &Value,
    question: &str,
    mut remember_source: impl FnMut(&str, &str, Option<&str>),
) -> Option<(String, AssistantAddressChoices)> {
    let data = try_tool_data(result)?;
    if data.get("lookup_status").and_then(Value::as_str) != Some("needs_selection") {
        return None;
    }
    let matches = data.get("matches").and_then(Value::as_array)?;
    if !(2..=6).contains(&matches.len()) {
        return None;
    }
    let text_field = |node: &Value, name: &str| -> Option<String> {
        let s = node.get(name)?.as_str()?;
        if s.trim().is_empty() || s.chars().count() > 256 || has_control_chars(s) {
            return None;
        }
        Some(s.trim().to_owned())
    };
    let question_prefix: String = question.trim().chars().take(160).collect();
    let mut options: Vec<AssistantAddressChoice> = Vec::new();
    for m in matches {
        if m.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let id = text_field(m, "source_id");
        let source = text_field(m, "source_label").or_else(|| {
            let id = id.as_ref()?;
            session.source_catalogue.get(id).cloned().or_else(|| {
                REGION_CHOICES
                    .iter()
                    .find(|(key, _)| key == id)
                    .map(|(_, name)| name.to_string())
            })
        });
        let settlement = text_field(m, "settlement");
        let label = match (settlement.as_deref(), source.as_deref()) {
            (Some(s), Some(src)) => format!("{s} — {src}"),
            (Some(s), None) => s.to_owned(),
            (None, Some(src)) => src.to_owned(),
            (None, None) => return None,
        };
        if options.iter().any(|o| o.label == label) {
            continue;
        }
        let place = match (settlement.as_deref(), source.as_deref()) {
            (Some(s), Some(src)) => format!("{s}, {src}"),
            _ => label.clone(),
        };
        let follow_up = if question_prefix.is_empty() {
            place
        } else {
            format!("{question_prefix} ({place})")
        };
        if let Some(id) = id.as_deref() {
            remember_source(&follow_up, id, settlement.as_deref());
        }
        options.push(AssistantAddressChoice {
            address: None,
            label,
            follow_up: Some(follow_up),
        });
    }
    if options.len() < 2 {
        return None;
    }
    let mut text = String::from("Знайшов кілька варіантів, уточніть, будь ласка:");
    for (i, o) in options.iter().enumerate() {
        text.push_str(&format!("\n{}. {}", i + 1, o.label));
    }
    text.push_str("\n\nМожна також написати область або вулицю з номером будинку.");
    let prompt = "Знайшов кілька варіантів — оберіть потрібний або напишіть область чи вулицю з номером будинку."
        .to_owned();
    Some((text, AssistantAddressChoices { prompt, options }))
}

/// The catalogue includes retired preset keys. A group needs actual hourly data
/// in a published day for this exact source, not just an entry in available_groups.
pub(super) fn has_published_group(arguments: &Value, result: &Value) -> bool {
    read_group_candidate(arguments, result).is_some()
}

fn group_has_hours(data: &Value, group: &str) -> bool {
    if data.pointer("/freshness/is_stale").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    data.get("days")
        .and_then(Value::as_array)
        .is_some_and(|days| {
            days.iter().any(|day| {
                day.get("groups")
                    .and_then(|groups| groups.get(group))
                    .and_then(|entry| entry.get("hours"))
                    .and_then(Value::as_object)
                    .is_some_and(|hours| !hours.is_empty())
            })
        })
}

pub(super) fn region_choices_for(
    group: &str,
    regions: &[&str],
) -> (String, AssistantAddressChoices) {
    let text = match regions {
        [] => format!(
            "Не вдалося підтвердити групу {group} в опублікованих графіках. Перевірте номер або напишіть область чи адресу."
        ),
        [region] => format!(
            "Знайшов групу {group} у графіку «{region}». Оберіть цей регіон або напишіть інший регіон чи адресу."
        ),
        _ => format!(
            "У кількох регіонах є графік для групи {group}. Оберіть регіон або напишіть його назву чи адресу."
        ),
    };
    let options = regions
        .iter()
        .map(|region| AssistantAddressChoice {
            address: None,
            label: (*region).to_owned(),
            follow_up: Some(format!("група {group}, {region}")),
        })
        .collect();
    let choices = AssistantAddressChoices {
        prompt: text.clone(),
        options,
    };
    (text, choices)
}

pub(crate) fn read_group_candidate(
    arguments: &Value,
    result: &Value,
) -> Option<AssistantGroupCandidate> {
    let data = try_tool_data(result)?;
    let requested_source = arguments.get("source_id").and_then(Value::as_str)?;
    let requested_group = arguments.get("group").and_then(Value::as_str)?;
    let source_id = data.get("source_id").and_then(Value::as_str)?;
    let selected = data.get("selected_group").and_then(Value::as_str)?;
    let available = data.get("available_groups").and_then(Value::as_array)?;
    if matches!(
        data.get("availability").and_then(Value::as_str),
        Some("pending" | "unavailable" | "stale" | "not_found")
    ) {
        return None;
    }
    if source_id != requested_source
        || source_id.trim().is_empty()
        || source_id.chars().count() > 64
        || has_control_chars(source_id)
        || selected.trim().is_empty()
        || selected.chars().count() > 40
        || has_control_chars(selected)
        || requested_group.trim().is_empty()
        || requested_group.chars().count() > 40
        || has_control_chars(requested_group)
    {
        return None;
    }
    let published: HashSet<&str> = available.iter().filter_map(Value::as_str).collect();
    let canonical = if published.contains(requested_group) {
        requested_group.to_owned()
    } else {
        format!("GPV{requested_group}")
    };
    if canonical == selected && published.contains(selected) && group_has_hours(&data, selected) {
        Some(AssistantGroupCandidate {
            source_id: source_id.to_owned(),
            group: selected.to_owned(),
        })
    } else {
        None
    }
}

pub(crate) fn requests_select_only_group(
    requests: &[Value],
    selected: &AssistantGroupCandidate,
    result: &Value,
) -> bool {
    let Some(data) = try_tool_data(result) else {
        return false;
    };
    let Some(available) = data.get("available_groups").and_then(Value::as_array) else {
        return false;
    };
    let published: HashSet<&str> = available.iter().filter_map(Value::as_str).collect();
    for req in requests {
        if req.get("source_id").and_then(Value::as_str) != Some(selected.source_id.as_str()) {
            return false;
        }
        match req.get("group") {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) if s.is_empty() => continue,
            Some(Value::String(raw)) => {
                let canonical = if published.contains(raw.as_str()) {
                    raw.clone()
                } else {
                    format!("GPV{raw}")
                };
                if canonical != selected.group {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

pub(crate) fn is_explicit_group_request(question: &str, group: &AssistantGroupCandidate) -> bool {
    let key = group.group.strip_prefix("GPV").unwrap_or(&group.group);
    if let Some(requested) = AssistantRequestedDay::read_group_choice(question) {
        let req_key = if requested.len() >= 3
            && requested
                .get(..3)
                .is_some_and(|p| p.eq_ignore_ascii_case("GPV"))
        {
            requested.get(3..).unwrap_or(&requested)
        } else {
            requested.as_str()
        };
        return req_key.eq_ignore_ascii_case(key);
    }
    let escaped = regex::escape(key);
    let token = format!(r"(?<![\p{{L}}\p{{N}}.])(?:GPV)?{escaped}(?![\p{{L}}\p{{N}}]|\.\d)");
    let pat1 = format!(
        r"(?i)\b(?:груп(?:а|у|і|и|ою|па|пу|пы|пе)|черг(?:а|у|і|и|ою)|черзі|очеред[ьи]|group)\s*(?:[:№]\s*)?{token}"
    );
    let pat2 = format!(r"(?i)(?<![\p{{L}}\p{{N}}])GPV{escaped}(?![\p{{L}}\p{{N}}]|\.\d)");
    let pat3 = format!(r"(?i)\A(?:(?:а|тепер)\s+)?{token}[?!.]?\z");
    fancy_regex::Regex::new(&pat1)
        .ok()
        .is_some_and(|re| re.is_match(question).unwrap_or(false))
        || fancy_regex::Regex::new(&pat2)
            .ok()
            .is_some_and(|re| re.is_match(question).unwrap_or(false))
        || fancy_regex::Regex::new(&pat3)
            .ok()
            .is_some_and(|re| re.is_match(question.trim()).unwrap_or(false))
}

pub(crate) fn try_exact_search_preview(
    data: &Value,
    expected: &AssistantAddressCandidate,
) -> Option<Value> {
    if data.get("ambiguous").and_then(Value::as_bool) != Some(false)
        || data.get("has_more").and_then(Value::as_bool) != Some(false)
    {
        return None;
    }
    let matches = data.get("matches").and_then(Value::as_array)?;
    if matches.len() != 1 {
        return None;
    }
    let m = matches.first()?;
    if read_address_candidate(m).as_ref() != Some(expected)
        || m.get("match_kind").and_then(Value::as_str) != Some("exact_normalized")
    {
        return None;
    }
    let nested = m.get("preview").and_then(Value::as_object)?;
    let state = nested.get("state").and_then(Value::as_object)?;
    let identity = state.get("address")?;
    if read_address_candidate(identity).as_ref() != Some(expected) {
        return None;
    }
    let mut root: Map<String, Value> = m.as_object()?.clone();
    root.remove("preview");
    root.remove("match_kind");
    for (k, v) in nested {
        if matches!(
            k.as_str(),
            "source_id"
                | "settlement"
                | "street"
                | "building"
                | "source_label"
                | "address_label"
                | "address_display"
        ) {
            if m.get(k).and_then(Value::as_str) != v.as_str() || !v.is_string() {
                return None;
            }
            continue;
        }
        root.insert(k.clone(), v.clone());
    }
    Some(Value::Object(root))
}

pub(crate) fn state_address_matches(data: &Value, expected: &AssistantAddressCandidate) -> bool {
    let Some(state) = data.get("state").and_then(Value::as_object) else {
        return true;
    };
    let Some(address) = state.get("address") else {
        return true;
    };
    read_address_candidate(address).as_ref() == Some(expected)
}

pub(crate) fn remember_schedule_evidence(
    evidence: &mut Vec<ScheduleEvidence>,
    tool: &str,
    arguments: &Value,
    result: &Value,
    confirmed_address: Option<&AssistantAddressCandidate>,
) {
    let data = try_tool_data(result);
    if tool == "address_preview" {
        if let Some(requested) = read_address_candidate(arguments) {
            let verified = data.as_ref().is_some_and(|d| {
                read_address_candidate(d).as_ref() == Some(&requested)
                    && state_address_matches(d, &requested)
            });
            evidence.push(ScheduleEvidence {
                tool: tool.to_owned(),
                data: data.unwrap_or(Value::Null),
                address: Some(requested),
                group: None,
                verified,
            });
        }
    } else if tool == "search_addresses" {
        if let Some(confirmed) = confirmed_address {
            let preview = data
                .as_ref()
                .and_then(|d| try_exact_search_preview(d, confirmed));
            let verified = preview.is_some();
            evidence.push(ScheduleEvidence {
                tool: tool.to_owned(),
                data: preview.unwrap_or(Value::Null),
                address: Some(confirmed.clone()),
                group: None,
                verified,
            });
        }
    } else if tool == "address_state" {
        if let Some(d) = data {
            if let (Some(owned), Some(req_id), Some(actual_id)) = (
                read_address_candidate(&d),
                arguments.get("subscription_id").and_then(Value::as_i64),
                d.get("subscription_id").and_then(Value::as_i64),
            ) {
                if actual_id == req_id {
                    let verified = state_address_matches(&d, &owned);
                    evidence.push(ScheduleEvidence {
                        tool: tool.to_owned(),
                        data: d,
                        address: Some(owned),
                        group: None,
                        verified,
                    });
                }
            }
        }
    } else if tool == "get_schedule" {
        let group = data
            .as_ref()
            .and_then(|_| read_group_candidate(arguments, result));
        let verified = group.is_some();
        evidence.push(ScheduleEvidence {
            tool: tool.to_owned(),
            data: data.unwrap_or(Value::Null),
            address: None,
            group,
            verified,
        });
    }
}

pub(crate) fn try_verified_schedule_reply(
    evidence: &[ScheduleEvidence],
    expected_address: Option<&AssistantAddressCandidate>,
    expected_group: Option<&AssistantGroupCandidate>,
    allow_group: bool,
    explicit_group: bool,
    day: AssistantRequestedDay,
    now: DateTime<Utc>,
) -> Option<String> {
    let expected_address = if explicit_group {
        None
    } else if let Some(addr) = expected_address {
        Some(addr)
    } else {
        let mut unique: Vec<&AssistantAddressCandidate> = Vec::new();
        for item in evidence {
            if let Some(ref addr) = item.address {
                if !unique.contains(&addr) {
                    unique.push(addr);
                }
            }
        }
        if unique.len() == 1 {
            unique.first().copied()
        } else if unique.len() > 1 {
            return None;
        } else {
            None
        }
    };

    // Select authority BEFORE formatting. An incomplete or stale current address must
    // never fall through to another address, a regional group, or an older successful read.
    let selected = if let Some(addr) = expected_address {
        evidence
            .iter()
            .rev()
            .find(|item| item.address.as_ref() == Some(addr))
    } else if allow_group {
        expected_group.and_then(|grp| {
            evidence
                .iter()
                .rev()
                .find(|item| item.group.as_ref() == Some(grp))
        })
    } else {
        None
    };

    if selected.is_none() && !evidence.iter().any(|item| item.tool == "get_schedule") {
        return None;
    }
    if let Some(sel) = selected {
        if sel.verified {
            if let Some(answer) =
                AssistantReplyEvidence::try_build_schedule_reply(&sel.data, day, now)
            {
                return Some(answer);
            }
        }
    }
    Some(format!(
        "Не вдалося підтвердити повний погодинний графік на {}{} Стан поточного відключення та тижневий шаблон не замінюють графік на цю дату. Спробуйте оновити пізніше.",
        day.date.format("%d.%m.%Y"),
        if expected_address.is_some() {
            " для цієї адреси."
        } else {
            "."
        }
    ))
}

pub(crate) fn try_verified_power_status_reply(
    evidence: &[ScheduleEvidence],
    expected_address: Option<&AssistantAddressCandidate>,
    expected_group: Option<&AssistantGroupCandidate>,
    allow_group: bool,
    explicit_group: bool,
    now: DateTime<Utc>,
    focus: crate::evidence::PowerQuestion,
) -> Option<String> {
    let expected_address = if explicit_group {
        None
    } else if let Some(addr) = expected_address {
        Some(addr)
    } else {
        let mut unique: Vec<&AssistantAddressCandidate> = Vec::new();
        for item in evidence {
            if let Some(ref addr) = item.address {
                if !unique.contains(&addr) {
                    unique.push(addr);
                }
            }
        }
        if unique.len() == 1 {
            unique.first().copied()
        } else if unique.len() > 1 {
            return Some(AssistantReplyEvidence::UNKNOWN_POWER_STATUS.to_owned());
        } else {
            None
        }
    };

    let selected = if let Some(addr) = expected_address {
        evidence
            .iter()
            .rev()
            .find(|item| item.address.as_ref() == Some(addr))
    } else if allow_group {
        expected_group.and_then(|grp| {
            evidence
                .iter()
                .rev()
                .find(|item| item.group.as_ref() == Some(grp))
        })
    } else {
        None
    };

    if selected.is_none()
        && expected_address.is_none()
        && expected_group.is_none()
        && evidence.is_empty()
    {
        return None;
    }
    if let Some(sel) = selected {
        if sel.verified {
            if let Some(answer) = AssistantReplyEvidence::power_reply(&sel.data, now, focus) {
                return Some(answer);
            }
        }
    }
    Some(AssistantReplyEvidence::UNKNOWN_POWER_STATUS.to_owned())
}

pub(crate) fn remember_verified_address_source(
    session: &mut Conversation,
    tool: &str,
    result: &Value,
    confirmed_address: Option<&AssistantAddressCandidate>,
) {
    let Some(confirmed) = confirmed_address else {
        return;
    };
    let Some(mut data) = try_tool_data(result) else {
        return;
    };
    if tool == "search_addresses" {
        let Some(preview) = try_exact_search_preview(&data, confirmed) else {
            return;
        };
        data = preview;
    } else if tool != "address_preview" || read_address_candidate(&data).as_ref() != Some(confirmed)
    {
        return;
    }

    let Some(state) = data.get("state").and_then(Value::as_object) else {
        return;
    };
    let Some(identity) = state.get("address") else {
        return;
    };
    if read_address_candidate(identity).as_ref() != Some(confirmed) {
        return;
    }
    let Some(label) = data.get("source_label").and_then(Value::as_str) else {
        return;
    };
    if label.trim().is_empty()
        || label.chars().count() > 256
        || has_control_chars(label)
        || (session.source_catalogue.len() >= 32
            && !session.source_catalogue.contains_key(&confirmed.source_id))
    {
        return;
    }
    session
        .source_catalogue
        .insert(confirmed.source_id.clone(), label.to_owned());
}

pub(crate) fn remember_source_catalogue(session: &mut Conversation, tool: &str, result: &Value) {
    if !matches!(
        tool,
        "list_sources" | "source_building_stats" | "service_overview"
    ) {
        return;
    }
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let Some(sources) = result
        .get("structuredContent")
        .and_then(|sc| sc.get("sources"))
        .and_then(Value::as_array)
    else {
        return;
    };
    if tool == "list_sources" {
        session.source_catalogue.clear();
    }
    for src in sources {
        let Some(obj) = src.as_object() else {
            continue;
        };
        let id = obj
            .get("source_id")
            .and_then(Value::as_str)
            .or_else(|| obj.get("id").and_then(Value::as_str));
        let label = obj.get("source_label").and_then(Value::as_str);
        let (Some(id), Some(label)) = (id, label) else {
            continue;
        };
        if id.trim().is_empty() || id.chars().count() > 64 || label.trim().is_empty() {
            continue;
        }
        if session.source_catalogue.len() >= 32 && !session.source_catalogue.contains_key(id) {
            continue;
        }
        session
            .source_catalogue
            .insert(id.to_owned(), truncate_chars(label, 256).to_owned());
    }
}

pub(crate) fn remember_selected_source(
    session: &mut Conversation,
    tool: &str,
    arguments: &Value,
    result: &Value,
) {
    if !matches!(tool, "get_schedule" | "source_building_stats") || !result.is_object() {
        return;
    }
    let data = result.get("structuredContent").unwrap_or(result);
    let source_id = arguments
        .get("source_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let failed = result.get("isError").and_then(Value::as_bool) == Some(true) || !data.is_object();
    if tool == "source_building_stats"
        && (failed
            || data.get("complete").and_then(Value::as_bool) != Some(true)
            || data.get("exact").and_then(Value::as_bool) != Some(true))
    {
        if session
            .selected_source
            .as_ref()
            .and_then(|s| s.source_id.as_deref())
            != source_id.as_deref()
        {
            session.selected_source = None;
        }
        return;
    }
    if failed {
        if session
            .selected_source
            .as_ref()
            .and_then(|s| s.source_id.as_deref())
            != source_id.as_deref()
        {
            session.selected_source = None;
        }
        return;
    }
    if tool == "get_schedule" && source_id.as_deref().is_none_or(|s| s.trim().is_empty()) {
        return;
    }
    if source_id.as_ref().is_some_and(|s| s.chars().count() > 200) {
        return;
    }
    let mut label = data
        .get("source_label")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if label.is_none() {
        if let Some(sources) = data.get("sources").and_then(Value::as_array) {
            for item in sources {
                if item.get("source_id").and_then(Value::as_str) == source_id.as_deref() {
                    if let Some(name) = item.get("source_label").and_then(Value::as_str) {
                        label = Some(name.to_owned());
                    }
                }
            }
        }
    }
    let final_label = if source_id.is_none() {
        Some("усі джерела".to_owned())
    } else {
        label
            .filter(|s| !s.is_empty())
            .map(|s| truncate_chars(&s, 256).to_owned())
    };
    session.selected_source = Some(SelectedSource {
        source_id,
        label: final_label,
    });
}
