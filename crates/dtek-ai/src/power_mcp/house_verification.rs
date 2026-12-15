//! Read-through for a named house outside the MCP address cache. A street hit
//! alone must never become a confirmed address or create a subscription.

use super::address_query::split_house;
use super::evidence_helpers::{
    mentions_building, read_address_candidate, read_street, try_tool_data,
};
use super::{
    json, AssistantAddressCandidate, AssistantError, CancellationToken, StreetWarmer, Value,
};

/// Global scans hit MCP read_limit. Search individual catalogues and compare
/// only exact street hits. A failed house check is not proof of absence.
pub(super) async fn regional_search(
    mcp: &mut super::McpConnection,
    warmer: &dyn StreetWarmer,
    query: &str,
    deadline: &CancellationToken,
) -> Result<Option<Value>, AssistantError> {
    let Some(typed) = split_house(query).1 else {
        return Ok(None);
    };
    let mut houses = Vec::new();
    let mut suggestions = Vec::new();
    let mut more_suggestions = false;
    let mut streets = Vec::new();
    let mut complete = true;
    for (id, _) in super::REGION_CHOICES {
        let args = json!({"query":query,"limit":10,"source_id":id});
        let result = mcp.call("search_addresses", &args, deadline).await?;
        let Some(data) = try_tool_data(&result) else {
            complete = false;
            continue;
        };
        if !matches!(
            data["lookup_status"].as_str(),
            Some("not_found" | "found" | "needs_selection" | "pending")
        ) || data["reason"] == "catalog_not_cached"
        {
            complete = false;
            continue;
        }
        let mut exact = false;
        for row in data["matches"].as_array().into_iter().flatten() {
            // A fuzzy street may be offered for confirmation only. A different
            // house suffix must not become a suggestion for this recording.
            if row["match_kind"] == "suggestion"
                && row["source_id"] == id
                && read_address_candidate(row)
                    .is_some_and(|a| mentions_building(typed, &a.building))
            {
                more_suggestions |= data["has_more"] == true;
                suggestions.push(row.clone());
            }
            if row["match_kind"] != "exact_normalized" {
                continue;
            }
            if row["source_id"] != id
                || !row["building"]
                    .as_str()
                    .is_some_and(|s| mentions_building(typed, s))
            {
                complete = false;
                continue;
            }
            exact = true;
            houses.push(row.clone());
        }
        for row in data["catalog_streets"].as_array().into_iter().flatten() {
            if row["match_kind"] != "exact_street" {
                continue;
            }
            if row["source_id"] != id
                || !row["requested_building"]
                    .as_str()
                    .is_some_and(|s| mentions_building(typed, s))
            {
                complete = false;
                continue;
            }
            exact = true;
            streets.push(row.clone());
        }
        // Exact results precede fuzzy suggestions. A truncated exact set cannot be unique.
        if exact && data["has_more"] == true {
            complete = false;
        }
    }
    if houses.is_empty() && streets.is_empty() {
        if suggestions.is_empty() {
            return Ok(None);
        }
        let more = !complete || more_suggestions || suggestions.len() > 10;
        suggestions.truncate(10);
        return Ok(Some(json!({"structuredContent":{
            "lookup_status":"needs_selection","reason":"select_address",
            "matches":suggestions,"catalog_streets":[],"ambiguous":true,
            "has_more":more,"clarification_fields":["address_choice"]
        }})));
    }
    Ok(Some(
        narrow_by_house(houses, streets, typed, complete, warmer, deadline).await?,
    ))
}

async fn narrow_by_house(
    mut houses: Vec<Value>,
    streets: Vec<Value>,
    typed: &str,
    mut complete: bool,
    warmer: &dyn StreetWarmer,
    deadline: &CancellationToken,
) -> Result<Value, AssistantError> {
    let mut pending = Vec::new();
    let mut absent = Vec::new();
    let prefix = numeric_prefix(typed);
    for row in streets {
        let Some((source_id, settlement, street)) = read_street(&row) else {
            complete = false;
            continue;
        };
        if houses.iter().any(|h| {
            h["source_id"] == source_id && h["settlement"] == settlement && h["street"] == street
        }) {
            continue;
        }
        if pending.len() + absent.len() + houses.len() >= 8 || prefix.is_empty() {
            complete = false;
            pending.push(row);
            continue;
        }
        let addr = AssistantAddressCandidate {
            source_id,
            settlement,
            street,
            building: typed.into(),
        };
        let Some(numbers) = warmer
            .house_numbers(&addr, prefix, deadline.clone())
            .await?
        else {
            pending.push(row);
            continue;
        };
        let (exact, _) = house_variants(typed, numbers);
        if exact.is_empty() {
            absent.push(row);
            continue;
        }
        for number in exact {
            let mut found = row.clone();
            found["building"] = json!(number);
            found["match_kind"] = json!("exact_normalized");
            found.as_object_mut().map(|obj| obj.remove("address_label"));
            houses.push(found);
        }
    }
    if houses.is_empty() && pending.is_empty() {
        pending = absent;
    }
    let unique = complete && houses.len() == 1 && pending.is_empty();
    if unique && houses[0].get("preview").is_none() {
        if let Some(address) = read_address_candidate(&houses[0]) {
            if let Some(result) = confirmed(
                &address,
                warmer,
                deadline,
                houses[0]["source_label"].as_str(),
            )
            .await?
            {
                return Ok(result);
            }
        }
    }
    let status = if unique { "found" } else { "needs_selection" };
    let reason = if unique {
        "exact_verified_house"
    } else if houses.is_empty() {
        "select_street"
    } else {
        "select_address"
    };
    Ok(
        json!({"structuredContent":{"lookup_status":status,"reason":reason,"matches":houses,"catalog_streets":pending,
        "ambiguous":!unique,"has_more":!complete,"next_action":if unique{"show_address"}else{reason},
        "clarification_fields":if unique{json!([])}else{json!(["address_choice"])}}}),
    )
}

fn requested_house(data: &Value, query: &str) -> Option<AssistantAddressCandidate> {
    if !matches!(
        (data["lookup_status"].as_str(), data["reason"].as_str()),
        (
            Some("not_found"),
            Some("house_not_in_subscribed_cache" | "house_not_in_cached_response")
        ) | (Some("pending"), Some("house_data_not_cached"))
    ) || data["ambiguous"] != false
        || data["has_more"] != false
        || !data["matches"].as_array()?.is_empty()
        || data
            .get("clarification_fields")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    let [street] = data["catalog_streets"].as_array()?.as_slice() else {
        return None;
    };
    if street["match_kind"] != "exact_street" {
        return None;
    }
    let (source_id, settlement, street_name) = read_street(street)?;
    let building = street["requested_building"].as_str()?;
    // Check the actual trailing number, not a number embedded in the street name.
    let (_, typed) = split_house(query.trim());
    if split_house(building).1 != Some(building) || !mentions_building(typed?, building) {
        return None;
    }
    Some(AssistantAddressCandidate {
        source_id,
        settlement,
        street: street_name,
        building: building.to_owned(),
    })
}

fn house_choices(
    address: &AssistantAddressCandidate,
    numbers: Vec<String>,
    label: Option<&str>,
) -> Value {
    let has_more = numbers.len() > 10;
    let matches: Vec<_> = numbers
        .into_iter()
        .take(10)
        .map(|number| {
            let mut row = json!(address);
            row["building"] = json!(number);
            row["match_kind"] = json!("suggestion");
            if let Some(label) = label {
                row["source_label"] = json!(label);
            }
            row
        })
        .collect();
    json!({"structuredContent":{
        "lookup_status":"needs_selection", "reason":"select_address",
        "ambiguous":true, "has_more":has_more, "matches":matches,
        "clarification_fields":["address_choice"], "next_action":"select_address"
    }})
}

fn numeric_prefix(number: &str) -> &str {
    let len = number.bytes().take_while(u8::is_ascii_digit).count();
    &number[..len]
}

fn house_variants(requested: &str, numbers: Vec<String>) -> (Vec<String>, Vec<String>) {
    let prefix = numeric_prefix(requested);
    let mut exact = Vec::new();
    let mut alternatives = Vec::new();
    for number in numbers {
        if numeric_prefix(&number) != prefix || split_house(&number).1 != Some(number.as_str()) {
            continue;
        }
        if mentions_building(requested, &number) && mentions_building(&number, requested) {
            if !exact.contains(&number) {
                exact.push(number);
            }
        } else {
            let suffix = number[prefix.len()..].trim_start_matches([' ', '/', '-']);
            if suffix.chars().count() == 1
                && suffix.starts_with(char::is_alphabetic)
                && !alternatives.contains(&number)
            {
                alternatives.push(number);
            }
        }
    }
    (exact, alternatives)
}

pub(crate) async fn verify_house(
    result: Value,
    warmer: &dyn StreetWarmer,
    query: &str,
    deadline: &CancellationToken,
) -> Result<Value, AssistantError> {
    let Some(data) = try_tool_data(&result) else {
        return Ok(result);
    };
    let Some(mut address) = requested_house(&data, query) else {
        return Ok(result);
    };
    let label = data["catalog_streets"][0]["source_label"].as_str();
    let prefix = numeric_prefix(&address.building);
    if prefix.is_empty() {
        return Ok(result);
    }
    let plain = prefix == address.building;
    if plain {
        if let Some(found) = confirmed(&address, warmer, deadline, label).await? {
            return Ok(found);
        }
    }
    let numbers = tokio::select! {
        biased;
        () = deadline.cancelled() => return Err(AssistantError::Cancelled),
        numbers = warmer.house_numbers(&address, prefix, deadline.clone()) => numbers?,
    };
    let Some(numbers) = numbers else {
        return Ok(result);
    };
    let (exact, alternatives) = house_variants(&address.building, numbers);
    match exact.len() {
        0 if !alternatives.is_empty() => Ok(house_choices(&address, alternatives, label)),
        0 => {
            let mut data = data;
            data["reason"] = json!("house_not_in_catalogue");
            Ok(json!({"structuredContent":data}))
        }
        1 if plain => Ok(result),
        1 => {
            address.building = exact[0].clone();
            Ok(confirmed(&address, warmer, deadline, label)
                .await?
                .unwrap_or(result))
        }
        _ => Ok(house_choices(&address, exact, label)),
    }
}

async fn confirmed(
    address: &AssistantAddressCandidate,
    warmer: &dyn StreetWarmer,
    deadline: &CancellationToken,
    label: Option<&str>,
) -> Result<Option<Value>, AssistantError> {
    let response = tokio::select! {
        biased;
        () = deadline.cancelled() => return Err(AssistantError::Cancelled),
        response = warmer.lookup_house(address, deadline.clone()) => response,
    };
    let preview = match response {
        Ok(Some(preview)) => preview,
        Err(err @ (AssistantError::Cancelled | AssistantError::McpAccessDenied)) => {
            return Err(err)
        }
        _ => return Ok(None),
    };
    let state = &preview["state"];
    if read_address_candidate(&preview).as_ref() != Some(address)
        || read_address_candidate(&state["address"]).as_ref() != Some(address)
        || preview["is_stale"] == true
        || state["is_stale"] == true
        || state["lines"].as_array().is_none_or(Vec::is_empty)
    {
        return Ok(None);
    }
    // Rebuild both levels from verified fields. In particular the catalogue's
    // address_label is a street placeholder with no house number.
    let mut found = json!(address);
    found["match_kind"] = json!("exact_normalized");
    found["preview"] = json!({ "state": state });
    if let Some(label) = label {
        found["source_label"] = json!(label);
    }
    Ok(Some(json!({"structuredContent": {
        "lookup_status": "found", "reason": "exact_verified_house",
        "matches": [found], "has_more": false, "ambiguous": false,
        "next_action": "show_address", "clarification_fields": []
    }})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power_mcp::evidence_helpers::try_exact_search_preview;
    use crate::power_mcp::BoxFuture;

    struct Lookup(Option<Value>);
    impl StreetWarmer for Lookup {
        fn house_numbers<'a>(
            &'a self,
            _: &'a AssistantAddressCandidate,
            prefix: &'a str,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<Option<Vec<String>>, AssistantError>> {
            Box::pin(async move {
                assert_eq!(prefix, "61");
                Ok(Some(vec!["61/А".into(), "611".into()]))
            })
        }
        fn warm_street<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<bool, AssistantError>> {
            Box::pin(async { Err(AssistantError::Protocol) })
        }

        fn lookup_house<'a>(
            &'a self,
            expected: &'a AssistantAddressCandidate,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<Option<Value>, AssistantError>> {
            Box::pin(async move {
                assert_eq!(expected, &address());
                Ok(self.0.clone())
            })
        }
    }

    fn address() -> AssistantAddressCandidate {
        AssistantAddressCandidate {
            source_id: "kyiv".into(),
            settlement: String::new(),
            street: "вул. Тестова".into(),
            building: "61/А".into(),
        }
    }

    fn catalogue() -> Value {
        json!({"structuredContent": {
            "lookup_status": "not_found", "reason": "house_not_in_subscribed_cache",
            "matches": [], "has_more": false, "ambiguous": false,
            "catalog_streets": [{
                "match_kind": "exact_street", "source_id": "kyiv", "source_label": "Київ",
                "settlement": "", "street": "вул. Тестова", "requested_building": "61/А",
                "houses_cached": true, "address_label": "вул. Тестова, буд. -"
            }]
        }})
    }

    fn preview() -> Value {
        let mut preview = json!(address());
        preview["state"] = json!({"address": address(), "lines":[{"group":"GPV1.1"}]});
        preview
    }

    #[tokio::test]
    async fn house_verification_yields_evidence_for_the_exact_house_only(
    ) -> Result<(), AssistantError> {
        let mut response = catalogue();
        response["structuredContent"]["catalog_streets"][0]["requested_building"] = json!("61а");
        let result = verify_house(
            response,
            &Lookup(Some(preview())),
            "Тестова 61а",
            &CancellationToken::new(),
        )
        .await?;
        let data = &result["structuredContent"];
        assert_eq!(data["lookup_status"], "found");
        let loaded = try_exact_search_preview(data, &address()).ok_or(AssistantError::Protocol)?;
        assert_eq!(loaded["state"], preview()["state"]);
        assert_eq!(loaded["source_label"], "Київ");
        assert!(loaded.get("address_label").is_none());
        Ok(())
    }

    #[test]
    fn house_verification_preserves_ambiguous_spelling_and_numeric_boundaries() {
        let list = ["15А", "15/А", "15-Б", "15/1", "150", "151", "15А"];
        let variants = |typed| house_variants(typed, list.iter().map(|s| s.to_string()).collect());
        let (exact, alternatives) = variants("15a");
        assert_eq!(exact, ["15А", "15/А"]);
        assert_eq!(alternatives, ["15-Б"]);
        assert_eq!(variants("15/1").0, ["15/1"]);
        assert_eq!(variants("15").1, ["15А", "15/А", "15-Б"]);
        assert_eq!(variants("151").0, ["151"]);
        let choices = house_choices(&address(), exact, None);
        let data = &choices["structuredContent"];
        assert_eq!(data["lookup_status"], "needs_selection");
        assert_eq!(data["matches"][0]["match_kind"], "suggestion");
        assert!(data["matches"][0].get("preview").is_none());
    }

    #[test]
    fn house_verification_skips_ambiguous_or_invented_numbers() {
        let mut data = catalogue()["structuredContent"].take();
        for query in ["вул. Тестова", "61а вулиця Тестова 9", "вул. Тестова 61/1"]
        {
            assert!(requested_house(&data, query).is_none());
        }
        let query = "Тестова 61а";
        for (key, value) in [
            ("reason", json!("no_cached_match")),
            ("ambiguous", json!(true)),
            ("has_more", json!(true)),
            ("matches", json!([{}])),
            ("clarification_fields", json!(["street_choice"])),
            (
                "catalog_streets",
                json!([data["catalog_streets"][0], data["catalog_streets"][0]]),
            ),
        ] {
            let mut invalid = data.clone();
            invalid[key] = value;
            assert!(requested_house(&invalid, query).is_none(), "{key}");
        }
        data["catalog_streets"][0]["match_kind"] = json!("suggested_street");
        assert!(requested_house(&data, query).is_none());
    }

    #[tokio::test]
    async fn house_verification_preserves_uncertain_results_and_cancellation(
    ) -> Result<(), AssistantError> {
        let deadline = CancellationToken::new();
        let query = "Тестова 61а";
        let mut wrong = preview();
        wrong["state"]["address"]["building"] = json!("61");
        let mut stale = preview();
        stale["is_stale"] = json!(true);
        for unavailable in [None, Some(wrong), Some(stale)] {
            assert_eq!(
                verify_house(catalogue(), &Lookup(unavailable), query, &deadline).await?,
                catalogue()
            );
        }
        deadline.cancel();
        assert!(matches!(
            verify_house(catalogue(), &Lookup(Some(preview())), query, &deadline).await,
            Err(AssistantError::Cancelled)
        ));
        Ok(())
    }
}
