//! Keep address searches narrow and deterministic when the user already gave a location.
use std::sync::LazyLock;

pub(super) use super::house_verification::verify_house;
use super::{json, try_tool_data, AssistantError, CancellationToken, McpConnection, Value};
use crate::regex_util::StaticRegex;
use crate::requested_day::AssistantRequestedDay;

static INTRO: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(concat!(
        r"(?i)^(?:(?:ну|а|включать|увімкнуть|вимкнуть|відключать|дадуть|включат|отключат|выключат|будуть|вмикати|вимикати|по вулиці|по улице|на вулиці|на улице|будь ласка|пожалуйста|підкажи(?:те)?|подскажи(?:те)?|покажи|покажіть|скажи|скажіть|дай(?:те)?|",
        r"перевір(?:те)?|проверь(?:те)?|додай(?:те)?|добавь(?:те)?|добавити|підключи|подключи|підпиши|знайди|найди|",
        r"мені|мене|мне|нам|коли|когда|через (?:скільки|сколько)|о котрій|во сколько|буде|будет|чи|є|есть|яка|який|какой|какая|світло|світла|свет|света|",
        r"зараз|сьогодні|сегодня|на завтра|завтра|післязавтра|відключень|відключення|отключений|отключения|",
        r"граф[іи]к|розклад|расписание|групу|група|черга|чергу|адресу|адресою|адресі|адреса|адрес|за|для|по|на|у|в)",
        r"[\s,:?!–—]+)+"
    ))
});
static NUMBER: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(concat!(
        r"(?i)^(?P<street>.+?)[\s,]+(?:(?:буд(?:инок)?|д(?:ом)?)\.?\s*)?№?\s*",
        r"(?P<number>[0-9]{1,5}(?:\s*\p{L})?(?:\s*[-/]\s*(?:[0-9]{1,5}\s*\p{L}?|\p{L})){0,4}",
        r"(?:\s*,?\s*(?:корп(?:ус)?|к)\.?\s*\d{1,4})?)",
        r"(?:[\s,?!–—]+(?:покажи|покажіть|дай(?:те)?|скажи|підкажи|граф[іи]к|розклад|на|зараз|сьогодні|сегодня|завтра|",
        r"післязавтра|послезавтра|будь ласка|пожалуйста|світло|світла|свет|света|коли|когда|буде|будет|чи|є|есть|",
        r"відключень|відключення|отключений|отключения|яка|який|черга|група))*[.,?!]*$"
    ))
});
static EXCLUDE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(concat!(
        r"(?i)(?:\d[:.]\d|\d\p{L}?\s*(?:,|\b(?:і|та|и|або)\b)|\b(?:груп[аиуіы]|групп[ауы]|черг[аиуі]|очередь|gpv|року|рік|годин[иу]?|хвилин|",
        r"граф[іи]к|розклад|контакти|телефон|код|погода|погоду|днів|дня|статистик[ауи]|видали|удали|",
        r"скасуй|отмени|вимкни|включи|команда|запит|варіант|пункт|номер|час|о|до)\b)"
    ))
});
static STREET_TYPE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\b(?:вул(?:иця)?|ул(?:ица)?|просп(?:ект)?|пр-т|пров(?:улок)?|пер(?:еулок)?|бульв(?:ар)?|бул|площа|пл|шосе|наб(?:ережна)?)\b",
    )
});

/// Normalize common locative street endings while preserving town names and house suffixes.
pub(super) fn clean_street(s: &str) -> String {
    let flat = INTRO.replace_all(s, "");
    nominative_street(flat.trim())
}
pub(super) fn nominative_street(text: &str) -> String {
    static ENDING: LazyLock<StaticRegex> =
        LazyLock::new(|| StaticRegex::new(r"(?i)([\p{L}ʼ’'-]{2,}(?:ськ|цьк|зьк|арн|ов|чн))ій$"));
    ENDING.replace_all(text, "$1а").into_owned()
}

/// Extract one address, preserving the house suffix. Leave conflicting addresses to the dialogue.
pub(super) fn freeform_query(question: &str) -> Option<String> {
    if question.chars().count() > 320 {
        return None;
    }
    let flat = question.split_whitespace().collect::<Vec<_>>().join(" ");
    static TYPE: LazyLock<StaticRegex> =
        LazyLock::new(|| StaticRegex::new(r"(?i)\s+(?:на|по)\s+(?:вулиці|улице)\s+"));
    static JOINED: LazyLock<StaticRegex> =
        LazyLock::new(|| StaticRegex::new(r"(?i)([\p{L}]{3,})(\d{1,4}[\p{L}]?)[?!.]?$"));
    let body = INTRO.replace_all(&flat, "");
    let body = TYPE.replace_all(&body, ", вул. ");
    let body = JOINED.replace_all(&body, "$1 $2");
    let parts = NUMBER.captures(&body)?;
    let street = parts.name("street")?.as_str().trim_matches([' ', ',', ':']);
    let number = parts.name("number")?.as_str().trim();
    if !street
        .chars()
        .all(|c| c.is_alphanumeric() || " '’ʼ-.,–".contains(c))
        || street.chars().filter(|c| c.is_alphabetic()).count() < 3
        || street.split_whitespace().count() > 10
        || EXCLUDE.is_match(street)
        || NUMBER.is_match(street)
        || STREET_TYPE
            .replace_all(street, "")
            .trim_matches([' ', '.', ','])
            .is_empty()
        || (street.chars().any(|c| c.is_ascii_digit()) && !STREET_TYPE.is_match(street))
    {
        return None;
    }
    if AssistantRequestedDay::has_explicit_day(number)
        || known_source(street).is_some()
        || ["буд", "буд.", "будинок", "дом", "адреса"].contains(&street.to_lowercase().as_str())
    {
        return None;
    }
    let street = nominative_street(street);
    let query = format!("{street} {}", number.replace(',', ""));
    (query.chars().count() <= 240).then_some(query)
}

static TOWN: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)^(?:(?:м|місто|г|город|с|село|селище|смт)\.?\s+)?(?P<city>[\p{L}ʼ’'-]{3,}(?:\s+[\p{L}ʼ’'-]{2,}){0,3}?)(?:,\s*|\s+(?:вул|ул|просп|пров|пер|бульв|пр-т|бул|пл|шосе)\b)",
    )
});
const OBLASTS: &str = "Київська область Дніпропетровська область Одеська область Донецька область Миколаївська область";

pub(super) fn first_place(query: &str) -> Option<&str> {
    let query = query.trim_start();
    let before_number = NUMBER.captures(query)?.name("street")?.as_str();
    let mut words = before_number.split_whitespace();
    let first = words.next()?;
    let first = if matches!(
        first.to_lowercase().trim_end_matches('.'),
        "м" | "місто" | "г" | "город" | "с" | "смт" | "село" | "селище"
    ) {
        words.next()?
    } else {
        first
    };
    let second = words.next()?;
    let first = first.trim_end_matches(',');
    if known_source(first).is_some() {
        return Some(first);
    }
    if let Some(city) = TOWN.captures(before_number).and_then(|p| p.name("city")) {
        return (!STREET_TYPE.is_match(city.as_str())).then_some(city.as_str());
    }
    if first.chars().count() < 3
        || STREET_TYPE.is_match(first)
        || STREET_TYPE.is_match(second) && words.next().is_none()
    {
        return None;
    }
    Some(first)
}

pub(super) fn known_source(place: &str) -> Option<&'static str> {
    match place.trim().to_lowercase().as_str() {
        "київ" | "киев" | "києві" | "киеве" => Some("dtek-kyiv"),
        "київська область"
        | "киевская область"
        | "бровари"
        | "бровары"
        | "ірпінь"
        | "ирпень"
        | "бориспіль"
        | "борисполь"
        | "буча" => Some("dtek-kyiv-oblast"),
        "дніпро"
        | "днепр"
        | "дніпрі"
        | "днепре"
        | "кривий ріг"
        | "кривой рог"
        | "дніпропетровська область" => Some("dtek-dnipro"),
        "одеса" | "одесса" | "одесі" | "одессе" | "одеська область" => {
            Some("dtek-odesa")
        }
        "миколаїв" | "николаев" | "миколаївська область" => {
            Some("mykolaiv")
        }
        "донецька область" => Some("dtek-donetsk"),
        _ => None,
    }
}

fn read_limit(result: &Value) -> bool {
    result["structuredContent"]["lookup_status"] == "unavailable"
        && result["structuredContent"]["reason"] == "read_limit"
}

/// A catalogue choice can be an address outside the subscription cache. Request
/// only its exact public state. The caller rechecks both identities before use.
pub(super) async fn verify_preview(
    original: Value,
    warmer: &dyn super::StreetWarmer,
    selected: &super::AssistantAddressCandidate,
    deadline: &CancellationToken,
) -> Result<Value, AssistantError> {
    let missing = matches!(
        original["structuredContent"]["reason"].as_str(),
        Some(
            "house_not_in_subscribed_cache"
                | "house_data_not_cached"
                | "house_not_in_cached_response"
        )
    ) || (original["isError"] == true
        && original["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("Exact public cached address not found")));
    if !missing {
        return Ok(original);
    }
    let verified = tokio::select! {
        biased;
        () = deadline.cancelled() => return Err(AssistantError::Cancelled),
        res = warmer.lookup_house(selected, deadline.clone()) => res,
    };
    match verified {
        Ok(Some(preview))
            if super::read_address_candidate(&preview).as_ref() == Some(selected)
                && super::read_address_candidate(&preview["state"]["address"]).as_ref()
                    == Some(selected)
                && preview["state"]["lines"]
                    .as_array()
                    .is_some_and(|l| !l.is_empty()) =>
        {
            Ok(json!({"structuredContent":preview}))
        }
        Err(e @ (AssistantError::Cancelled | AssistantError::McpAccessDenied)) => Err(e),
        _ => Ok(original),
    }
}

pub(super) async fn search(
    mcp: &mut McpConnection,
    query: &str,
    source: Option<&str>,
    settlement: Option<&str>,
    deadline: &CancellationToken,
    budget: usize,
    can_resolve: bool,
) -> Result<(Value, usize), AssistantError> {
    if budget == 0 {
        return Err(AssistantError::Protocol);
    }
    let settlement = settlement.filter(|s| !s.trim().is_empty());
    let place = settlement.or_else(|| first_place(query));
    let source = source
        .filter(|s| !s.is_empty())
        .or_else(|| place.and_then(known_source));
    let mut args = json!({"query":query,"limit":5});
    if let Some(id) = source {
        args["source_id"] = json!(id);
    }
    if let Some(city) = settlement {
        args["settlement"] = json!(city);
    }
    let initial = mcp.call("search_addresses", &args, deadline).await?;
    if !read_limit(&initial) || source.is_some() || budget < 3 || place.is_none() {
        return Ok((initial, 1));
    }

    let mut calls = 1;
    if let Some(city) = place
        .filter(|s| can_resolve && s.chars().count() <= 100 && !s.to_lowercase().contains("обл"))
    {
        // Exclude the large, settlement-less capital catalogue. It was already checked by
        // known_source, and cannot resolve a named regional settlement.
        let loc = mcp
            .call(
                "resolve_location",
                &json!({"query":format!("{city} {OBLASTS}"),"limit":6}),
                deadline,
            )
            .await?;
        calls += 1;
        if let Some(data) = try_tool_data(&loc) {
            if data["lookup_status"] == "needs_selection" {
                return Ok((loc, calls));
            }
            if let Some([row]) = data["matches"].as_array().map(Vec::as_slice) {
                if data["lookup_status"] == "matched"
                    && data["has_more"] == false
                    && row["enabled"] == true
                    && row["source_id"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                {
                    args["source_id"] = row["source_id"].clone();
                    if row["settlement"].is_string() {
                        args["settlement"] = row["settlement"].clone();
                    }
                    return Ok((
                        mcp.call("search_addresses", &args, deadline).await?,
                        calls + 1,
                    ));
                }
            }
        }
    }
    if budget - calls < 2
        || query.chars().count() + OBLASTS.chars().count() + 1 > 240
        || query.to_lowercase().contains("обл")
    {
        return Ok((initial, calls));
    }
    // A street without a town may exist in both Kyiv city and the surrounding regions.
    // Never accept one half as a unique match if the other half failed.
    let mut capital_args = args.clone();
    capital_args["source_id"] = json!("dtek-kyiv");
    let capital = mcp
        .call("search_addresses", &capital_args, deadline)
        .await?;
    args["query"] = json!(format!("{OBLASTS} {query}"));
    let regions = mcp.call("search_addresses", &args, deadline).await?;
    Ok((
        merge_results(&capital, &regions, query).unwrap_or(initial),
        calls + 2,
    ))
}

fn merge_results(capital: &Value, regions: &Value, query: &str) -> Option<Value> {
    let mut first = try_tool_data(capital)?;
    let mut other = try_tool_data(regions)?;
    for part in [&first, &other] {
        if !matches!(
            part["lookup_status"].as_str(),
            Some("not_found" | "found" | "needs_selection" | "pending")
        ) || part["reason"] == "catalog_not_cached"
        {
            return None;
        }
    }
    let found = |d: &Value| {
        ["matches", "catalog_streets"]
            .iter()
            .any(|k| d[*k].as_array().is_some_and(|a| !a.is_empty()))
    };
    if !found(&first) {
        std::mem::swap(&mut first, &mut other);
    }
    first["query"] = json!(query);
    if found(&other) {
        first["ambiguous"] = json!(true);
        first["has_more"] = json!(first["has_more"] == true || other["has_more"] == true);
        first["lookup_status"] = json!("needs_selection");
        for field in ["matches", "catalog_streets"] {
            let mut rows: Vec<_> = [&first, &other]
                .iter()
                .filter_map(|part| part[field].as_array())
                .flatten()
                .cloned()
                .collect();
            if rows.len() > 5 {
                first["has_more"] = json!(true);
                rows.truncate(5);
            }
            first[field] = json!(rows);
        }
        let kind = if first["matches"].as_array()?.is_empty() {
            "select_street"
        } else {
            "select_address"
        };
        first["reason"] = json!(kind);
        first["next_action"] = json!(kind);
        first["clarification_fields"] = if kind == "select_street" {
            json!(["street_choice"])
        } else {
            json!(["address_choice"])
        };
    }
    Some(json!({"structuredContent":first}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_user_number_and_not_the_question_or_day() {
        for (question, query) in [
            ("Вишняківська13б","Вишняківська 13б"),
            ("А, через скільки вимкнуть світло на Вишняківській, 13Б?", "Вишняківська 13Б"),
            ("Через сколько выключат свет на Ліхтарній 27?", "Ліхтарна 27"),
            ("О котрій увімкнуть світло на вулиці Миру, 8/А?", "Миру 8/А"),
            ("Підкажи, будь ласка, коли сьогодні вимкнуть світло у Києві на вулиці Ліхтарній, будинок 27?", "Києві, вул. Ліхтарна 27"),
            (
                "Додай адресу: Київ, вул. Нова, буд. 15 А",
                "Київ, вул. Нова 15 А",
            ),
            (
                "Бровари Незалежності 15/А покажи графік",
                "Бровари Незалежності 15/А",
            ),
            (
                "Покажи графік на завтра за адресою Ірпінь, Центральна 2/4",
                "Ірпінь, Центральна 2/4",
            ),
            (
                "Київ Харківське шосе 61-А, коли буде світло?",
                "Київ Харківське шосе 61-А",
            ),
            (
                "Добавь адрес Одесса ул. Тестовая 17, корп. 2",
                "Одесса ул. Тестовая 17 корп. 2",
            ),
            ("Київ вул. 8 Березня 3", "Київ вул. 8 Березня 3"),
            ("вул. Миру, 11Б сьогодні", "вул. Миру 11Б"),
        ] {
            assert_eq!(
                freeform_query(question).as_deref(),
                Some(query),
                "{question}"
            );
        }
    }

    #[test]
    fn ignores_time_group_date_and_multiple_buildings() {
        for question in [
            "Дніпро 3.1",
            "Київ група 3",
            "Графік 03.02.2027",
            "Київ 2026-12-13",
            "Коли буде світло о 15:00?",
            "Київ, Нова 15 і 17",
            "Видали адресу Київ Миру 5",
            "Погода на завтра",
            "15/А",
            "Київ 7",
            "буд. 8",
            "Київ, вул. Нова 2, вул. Миру 4",
        ] {
            assert_eq!(freeform_query(question), None, "{question}");
        }
    }

    #[test]
    fn scopes_only_the_place_before_the_street() {
        for (q, src) in [
            ("м. Київ, вул. Київська 3", Some("dtek-kyiv")),
            ("Київ Харківське шосе 61А", Some("dtek-kyiv")),
            ("Бровари Київська 15/А", Some("dtek-kyiv-oblast")),
            ("Кривий Ріг, вул. Поштова 15", Some("dtek-dnipro")),
            ("вул. Київська 7", None),
            ("Харківське шосе 61А", None),
        ] {
            assert_eq!(first_place(q).and_then(known_source), src, "{q}");
        }
    }

    #[test]
    fn never_auto_select_a_partial_or_ambiguous_result() {
        let a = json!({"structuredContent":{"lookup_status":"found","matches":[{"source_id":"dtek-kyiv"}]}});
        let b = json!({"structuredContent":{"lookup_status":"not_found","matches":[],"catalog_streets":[{"source_id":"dtek-kyiv-oblast"}]}});
        let result = merge_results(&a, &b, "Миру 5").unwrap();
        assert_eq!(
            result["structuredContent"]["lookup_status"],
            "needs_selection"
        );
        assert_eq!(result["structuredContent"]["ambiguous"], true);
        assert_eq!(
            result["structuredContent"]["catalog_streets"][0]["source_id"],
            "dtek-kyiv-oblast"
        );
        assert!(merge_results(&a, &json!({"isError":true}), "Миру 5").is_none());
        assert!(merge_results(
            &a,
            &json!({"structuredContent":{"lookup_status":"unavailable"}}),
            "Миру 5"
        )
        .is_none());
    }
}
