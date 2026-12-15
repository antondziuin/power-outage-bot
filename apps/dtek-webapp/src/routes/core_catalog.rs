use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Serialize;
use serde_json::json;

use dtek_core::comparers::compare_outage_groups as core_compare_outage_groups;
use dtek_core::regions::is_oe_region as core_is_oe_region;
use dtek_storage::PostSettingsStore;

use crate::backend::CatalogError;
use crate::problem_details::{
    data_api_unavailable, dtek_source_unavailable, json_error, problem_response,
};
use crate::query_guard::parse_query_pairs;
use crate::routes::json_ok;
use crate::state::{WebAppRuntimeConfig, WebAppState};
use crate::suggest::{normalize_search_text, ordinal_ignore_case_cmp, suggest_values};

pub(crate) fn is_oe_region(region_id: &str) -> bool {
    core_is_oe_region(Some(region_id))
}

/// `GET /api-prefix`
pub async fn api_prefix(State(state): State<Arc<WebAppState>>) -> Response {
    json_ok(&json!({ "apiPrefix": state.config.normalized_api_prefix() }))
}

/// `GET /{p}/health`
pub async fn health() -> Response {
    json_ok(&json!({ "ok": true }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RegionCapabilities {
    address_selection: bool,
    schedule_reminders: bool,
    house_outage_notifications: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RegionItem {
    id: String,
    name: String,
    requires_city: bool,
    capabilities: RegionCapabilities,
}

/// `GET /{p}/regions`
pub async fn regions(State(state): State<Arc<WebAppState>>) -> Response {
    let mut keys: Vec<String> = state
        .config
        .region_sources
        .keys()
        .filter(|id| state.config.data_api_enabled || !is_oe_region(id))
        .cloned()
        .collect();
    keys.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));

    let items: Vec<RegionItem> = keys
        .into_iter()
        .map(|id| {
            let is_dtek = PostSettingsStore::is_dtek_region(&id);
            let req_city = requires_city(&state.config, &id);
            let name = state.config.region_display_name(&id);
            RegionItem {
                capabilities: RegionCapabilities {
                    address_selection: !is_oe_region(&id),
                    schedule_reminders: is_dtek,
                    house_outage_notifications: is_dtek,
                },
                id,
                name,
                requires_city: req_city,
            }
        })
        .collect();

    json_ok(&items)
}

/// `GET /{p}/cities?regionId=&q=`
pub async fn cities(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let region_param = first_query_value(query, "regionId");
    let q_param = first_query_value(query, "q");

    let Some((region_id, source_url)) = try_resolve_region(region_param.as_deref(), &state.config)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid regionId.");
    };

    if is_oe_region(&region_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Для цього регіону оберіть групу без адреси.",
        );
    }

    if !requires_city(&state.config, &region_id) {
        return json_ok(&Vec::<String>::new());
    }

    match state
        .catalog_backend
        .fetch_city_candidates(&region_id, &source_url)
        .await
    {
        Ok(values) => {
            let suggestions = suggest_values(&values, q_param.as_deref(), 25);
            json_ok(&suggestions)
        }
        Err(err) => map_catalog_error(err, "Failed to load city catalog."),
    }
}

/// `GET /{p}/streets?regionId=&city=&q=&prefetch=`
pub async fn streets(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let region_param = first_query_value(query, "regionId");
    let city_param = first_query_value(query, "city");
    let q_param = first_query_value(query, "q");
    let prefetch = parse_bool_query(first_query_value(query, "prefetch").as_deref());

    let Some((region_id, source_url)) = try_resolve_region(region_param.as_deref(), &state.config)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid regionId.");
    };

    if is_oe_region(&region_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Для цього регіону оберіть групу без адреси.",
        );
    }

    let include_city = requires_city(&state.config, &region_id);
    let effective_query = if prefetch { None } else { q_param.as_deref() };
    let city_trimmed = city_param.as_deref().map(str::trim).unwrap_or("");

    let values = match state
        .catalog_backend
        .fetch_street_candidates(&region_id, &source_url, include_city, city_trimmed)
        .await
    {
        Ok(vals) => vals,
        Err(err) => return map_catalog_error(err, "Failed to load street catalog."),
    };

    if include_city && city_trimmed.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "City is required for selected region.",
        );
    }

    let limit = if prefetch { usize::MAX } else { 30 };
    let mut suggestions = suggest_values(&values, effective_query, limit);
    if state.config.data_api_enabled
        && include_city
        && values.iter().any(String::is_empty)
        && (effective_query.is_none_or(|q| q.trim().is_empty())
            || normalize_search_text("Без назви вулиці")
                .contains(&normalize_search_text(effective_query.unwrap_or(""))))
    {
        suggestions.insert(0, String::new());
    }

    json_ok(&suggestions)
}

/// `GET /{p}/houses?regionId=&city=&street=&q=&prefetch=`
pub async fn houses(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let region_param = first_query_value(query, "regionId");
    let city_param = first_query_value(query, "city");
    let street_param = first_query_value(query, "street");
    let q_param = first_query_value(query, "q");
    let prefetch = parse_bool_query(first_query_value(query, "prefetch").as_deref());

    let Some((region_id, source_url)) = try_resolve_region(region_param.as_deref(), &state.config)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid regionId.");
    };

    if is_oe_region(&region_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Для цього регіону оберіть групу без адреси.",
        );
    }

    let include_city = requires_city(&state.config, &region_id);
    let city_trimmed = city_param.as_deref().map(str::trim).unwrap_or("");
    let explicit_empty_regional_street = state.config.data_api_enabled
        && include_city
        && !city_trimmed.is_empty()
        && street_param.as_deref() == Some("");

    if street_param.as_deref().is_none_or(|s| s.trim().is_empty())
        && !explicit_empty_regional_street
    {
        return json_error(StatusCode::BAD_REQUEST, "Street is required.");
    }

    let street_trimmed = street_param.as_deref().map(str::trim).unwrap_or("");
    let houses_list = match state
        .catalog_backend
        .fetch_house_candidates(
            &region_id,
            &source_url,
            include_city,
            city_trimmed,
            street_trimmed,
        )
        .await
    {
        Ok(list) => list,
        Err(err) => return map_catalog_error(err, "Failed to load houses."),
    };

    if prefetch {
        return json_ok(&houses_list);
    }

    let suggestions = suggest_values(&houses_list, q_param.as_deref(), 40);
    json_ok(&suggestions)
}

/// `GET /{p}/address-group?regionId=&city=&street=&house=`
pub async fn address_group(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let region_param = first_query_value(query, "regionId");
    let city_param = first_query_value(query, "city");
    let street_param = first_query_value(query, "street");
    let house_param = first_query_value(query, "house");

    let Some((region_id, source_url)) = try_resolve_region(region_param.as_deref(), &state.config)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid regionId.");
    };

    if is_oe_region(&region_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Для цього регіону оберіть групу без адреси.",
        );
    }

    let include_city = requires_city(&state.config, &region_id);
    let city_trimmed = city_param.as_deref().map(str::trim).unwrap_or("");
    let explicit_empty_regional_street = state.config.data_api_enabled
        && include_city
        && !city_trimmed.is_empty()
        && street_param.as_deref() == Some("");

    let house_blank = house_param.as_deref().is_none_or(|h| h.trim().is_empty());
    let street_blank = street_param.as_deref().is_none_or(|s| s.trim().is_empty());
    if house_blank || (street_blank && !explicit_empty_regional_street) {
        return json_error(StatusCode::BAD_REQUEST, "Street and house are required.");
    }

    if include_city && city_trimmed.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "City is required for selected region.",
        );
    }

    let street_trimmed = street_param.as_deref().map(str::trim).unwrap_or("");
    let house_trimmed = house_param.as_deref().map(str::trim).unwrap_or("");

    match state
        .catalog_backend
        .resolve_address_group(
            &region_id,
            &source_url,
            include_city,
            city_trimmed,
            street_trimmed,
            house_trimmed,
        )
        .await
    {
        Ok(res) => {
            let comparison = if res.lines.len() > 1 {
                let groups: Vec<_> = res
                    .lines
                    .iter()
                    .map(|line| line.group_key.clone())
                    .collect();
                let tz = crate::schedule_analysis::resolve_response_timezone(Some(
                    &state.config.time_zone_id,
                ));
                let now = state.clock.now_utc();
                let slots = dtek_storage::bot_state::line_comparison_slots(
                    &state.config.state_database_path(),
                    &region_id,
                    &groups,
                    now,
                    tz,
                )
                .await
                .unwrap_or_default();
                Some(
                    json!({ "day": now.with_timezone(&tz).format("%d.%m").to_string(), "slots": slots }),
                )
            } else {
                None
            };
            let mut response = json!({
                "resolved": res.resolved,
                "groupKey": res.group_key,
                "groupLabel": res.group_label,
                "lines": res.lines,
                "error": res.error,
            });
            if let Some(data) = comparison {
                response["comparison"] = data;
            }
            json_ok(&response)
        }
        Err(err) => map_catalog_error(err, "Failed to resolve address group."),
    }
}

/// `GET /{p}/groups?regionId=&q=`
pub async fn groups(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let region_param = first_query_value(query, "regionId");
    let q_param = first_query_value(query, "q");

    let Some((region_id, source_url)) = try_resolve_region(region_param.as_deref(), &state.config)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid regionId.");
    };

    let raw_groups = match state
        .catalog_backend
        .fetch_group_candidates(&region_id, &source_url)
        .await
    {
        Ok(g) => g,
        Err(err) => return map_catalog_error(err, "Failed to load groups."),
    };

    let mut seen = HashSet::new();
    let mut all_groups: Vec<String> = raw_groups
        .into_iter()
        .filter(|g| !g.trim().is_empty())
        .filter(|g| seen.insert(g.to_ascii_lowercase()))
        .collect();
    all_groups.sort_by(|a, b| compare_outage_groups(a, b));

    let Some(q) = q_param.as_deref().filter(|s| !s.trim().is_empty()) else {
        return json_ok(&all_groups);
    };

    let normalized_query = normalize_search_text(q);
    let filtered: Vec<String> = all_groups
        .into_iter()
        .filter(|x| normalize_search_text(x).contains(&normalized_query))
        .collect();
    json_ok(&filtered)
}

pub(crate) fn requires_city(config: &WebAppRuntimeConfig, region_id: &str) -> bool {
    !is_oe_region(region_id)
        && !config
            .regions_without_city
            .iter()
            .any(|x| x.trim().eq_ignore_ascii_case(region_id))
}

fn try_resolve_region(
    input: Option<&str>,
    config: &WebAppRuntimeConfig,
) -> Option<(String, String)> {
    let trimmed = input?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (region_id, source_url) = config
        .region_sources
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))?;
    if source_url.trim().is_empty() {
        return None;
    }
    if !config.data_api_enabled && is_oe_region(region_id) {
        return None;
    }
    Some((region_id.clone(), source_url.clone()))
}

fn map_catalog_error(err: CatalogError, fallback_detail: &str) -> Response {
    match err {
        CatalogError::DtekSourceUnavailable {
            retry_after_seconds,
        } => dtek_source_unavailable(retry_after_seconds),
        CatalogError::DataApiUnavailable {
            code,
            retry_after_seconds,
        } => data_api_unavailable(&code, retry_after_seconds),
        CatalogError::BadGateway(msg) => {
            tracing::warn!(
                error = %msg,
                fallback = fallback_detail,
                "Address catalog upstream request failed"
            );
            problem_response(
                StatusCode::BAD_GATEWAY,
                None,
                fallback_detail.to_string(),
                None,
                None,
            )
        }
    }
}

pub(crate) fn first_query_value(query: Option<&str>, name: &str) -> Option<String> {
    parse_query_pairs(query)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

fn parse_bool_query(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// Outage group ordering delegated to `dtek_core::comparers::compare_outage_groups`.
pub(crate) fn compare_outage_groups(x: &str, y: &str) -> Ordering {
    core_compare_outage_groups(x, y)
}
