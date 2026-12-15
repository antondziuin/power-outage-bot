use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use dtek_core::comparers::{
    compare_outage_groups, ordinal_ignore_case_cmp, ordinal_ignore_case_eq,
};
use dtek_core::config::TelegramAddressWebAppOptions;
use dtek_core::proxy::ProviderProxy;
use dtek_core::schedule::active_group_keys;
use http::{Method, StatusCode};
use parking_lot::Mutex;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Value};
use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::clock::{Clock, SystemClock};
use crate::error::{DataApiAddressError, DataApiAddressUnavailableError};
use crate::http_util::{
    build_query_string, encode_uri_component, parse_json_bounded, read_bounded_body,
    sha256_upper_hex, BoundedReadError,
};

const API_PREFIX: &str = "api/integrations/v1/";
const MAXIMUM_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const JSON_MAX_DEPTH: usize = 48;
const CATALOGUE_CACHE_TTL_SECS: i64 = 30;
const CATALOGUE_CACHE_MAX_ENTRIES: usize = 256;
const WATCH_RENEWAL_TTL_SECS: i64 = 300;
const WATCH_RENEWAL_MAX_ENTRIES: usize = 256;
const WATCH_TTL_SECONDS: u32 = 600;
const USER_AGENT_VALUE: &str = "DTEK-AddressWebApp/1.0";

static TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\Adtek_service_[A-Za-z0-9_-]{43}\z").ok());

static GROUP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\AGPV[0-9]+\.[0-9]+\z").ok());

/// Street catalog keyed by settlement name (`StreetCatalogResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreetCatalogResult {
    pub success: bool,
    pub error: Option<String>,
    pub streets_by_city: HashMap<String, Vec<String>>,
}

impl StreetCatalogResult {
    pub fn ok(streets_by_city: HashMap<String, Vec<String>>) -> Self {
        Self {
            success: true,
            error: None,
            streets_by_city,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            streets_by_city: HashMap::new(),
        }
    }
}

/// Sorted, case-insensitively deduplicated candidate list (`ValueCandidatesResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValueCandidatesResult {
    pub success: bool,
    pub error: Option<String>,
    pub values: Vec<String>,
}

impl ValueCandidatesResult {
    pub fn ok<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            success: true,
            error: None,
            values: normalize_candidate_list(values),
        }
    }

    /// Preserves raw values (including literal empty street `""` for regional settlements).
    pub fn ok_raw(values: Vec<String>) -> Self {
        Self {
            success: true,
            error: None,
            values,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            values: Vec::new(),
        }
    }
}

/// House candidates list (`HouseCandidatesResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HouseCandidatesResult {
    pub success: bool,
    pub error: Option<String>,
    pub houses: Vec<String>,
}

impl HouseCandidatesResult {
    pub fn ok<I, S>(houses: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            success: true,
            error: None,
            houses: normalize_candidate_list(houses),
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            houses: Vec::new(),
        }
    }
}

/// Outage group candidates sorted by `compare_outage_groups` (`GroupCandidatesResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupCandidatesResult {
    pub success: bool,
    pub error: Option<String>,
    pub group_keys: Vec<String>,
}

impl GroupCandidatesResult {
    pub fn ok<I, S>(group_keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut out: Vec<String> = Vec::new();
        for raw in group_keys {
            let s = raw.into();
            if s.trim().is_empty() {
                continue;
            }
            if !out
                .iter()
                .any(|existing| ordinal_ignore_case_eq(existing, &s))
            {
                out.push(s);
            }
        }
        out.sort_by(|a, b| compare_outage_groups(a, b));
        Self {
            success: true,
            error: None,
            group_keys: out,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            group_keys: Vec::new(),
        }
    }
}

/// Single electrical feed / line associated with a building (`AddressLineResolution`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AddressLineResolution {
    pub id: String,
    pub label: String,
    pub group_key: String,
    pub group_label: String,
}

/// Resolution result for an address's outage group(s) (`AddressGroupResolutionResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressGroupResolutionResult {
    pub resolved: bool,
    pub error: Option<String>,
    pub group_key: Option<String>,
    pub group_label: Option<String>,
    pub lines: Vec<AddressLineResolution>,
}

impl AddressGroupResolutionResult {
    pub fn not_resolved(error: Option<impl Into<String>>) -> Self {
        Self {
            resolved: false,
            error: error.map(Into::into),
            group_key: None,
            group_label: None,
            lines: Vec::new(),
        }
    }

    pub fn found(
        group_key: impl Into<String>,
        group_label: impl Into<String>,
        lines: Option<Vec<AddressLineResolution>>,
    ) -> Self {
        let gk = group_key.into();
        let gl = group_label.into();
        let resolved_lines = match lines {
            Some(l) => l,
            None if gk.trim().is_empty() => Vec::new(),
            None => vec![AddressLineResolution {
                id: "1".to_string(),
                label: "Лінія 1".to_string(),
                group_key: gk.clone(),
                group_label: gl.clone(),
            }],
        };
        Self {
            resolved: true,
            error: None,
            group_key: Some(gk),
            group_label: Some(gl),
            lines: resolved_lines,
        }
    }

    pub fn found_multiple_lines(lines: Vec<AddressLineResolution>) -> Self {
        let first = lines.first();
        Self {
            resolved: true,
            error: None,
            group_key: first.map(|l| l.group_key.clone()),
            group_label: first.map(|l| l.group_label.clone()),
            lines,
        }
    }
}

/// Address lookup parameters for [`DataApiAddressClient::resolve_address_group`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressGroupQuery<'a> {
    pub region_id: &'a str,
    pub include_city: bool,
    pub city: &'a str,
    pub street: &'a str,
    pub house: &'a str,
}

struct SendRequest<'a> {
    method: Method,
    path: &'a str,
    body: Option<&'a Value>,
    allow_pending: bool,
}

struct CatalogueQuery<'a> {
    path: &'a str,
    field: &'a str,
    source: &'a str,
    settlement: Option<&'a str>,
    street: Option<&'a str>,
}

type CatalogueOutcome = Result<Vec<String>, DataApiAddressUnavailableError>;

struct CachedCatalogue {
    rx: watch::Receiver<Option<CatalogueOutcome>>,
    expires_at: DateTime<Utc>,
}

struct AddressClientInner {
    http: reqwest::Client,
    clock: Arc<dyn Clock>,
    max_response_bytes: usize,
    allow_http_for_tests: bool,
    watch_gate: Semaphore,
    watch_renewals: Mutex<HashMap<String, DateTime<Utc>>>,
    catalogues: Mutex<HashMap<String, CachedCatalogue>>,
}

/// Server-side, bounded transport to the central DTEK Data API catalog & live building-state
/// endpoints for `dtek-webapp` (faithful port of `DataApiAddressClient.cs`).
///
/// - Routes via `ProviderProxy` with `redirect::Policy::none()` (no redirects, no cookies).
/// - Requires HTTPS base URL + valid `dtek_service_*` bearer token (never echoed in errors).
/// - Enforces 8 MiB streaming body cap and JSON `MaxDepth = 48`.
/// - Coalesces concurrent catalog fetches in a 30s single-flight cache (max 256 entries) where
///   canceling one reader never aborts the shared in-flight fetch for other readers.
/// - Deduplicates temporary street `POST /watches` (TTL 600s) for 5 minutes (max 256 entries).
#[derive(Clone)]
pub struct DataApiAddressClient {
    inner: Arc<AddressClientInner>,
}

impl std::fmt::Debug for DataApiAddressClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataApiAddressClient")
            .field("max_response_bytes", &self.inner.max_response_bytes)
            .finish()
    }
}

impl DataApiAddressClient {
    /// Creates a production client routed through `ProviderProxy` with redirects disabled.
    pub fn create() -> Result<Self, anyhow::Error> {
        let http = ProviderProxy::create_reqwest_builder(false)?
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self::with_http_client(
            http,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        ))
    }

    /// Creates a client using an injected `reqwest::Client` (which MUST disable redirects).
    pub fn with_http_client(
        http: reqwest::Client,
        max_response_bytes: usize,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            inner: Arc::new(AddressClientInner {
                http,
                clock,
                max_response_bytes: max_response_bytes.max(1),
                allow_http_for_tests: false,
                watch_gate: Semaphore::new(1),
                watch_renewals: Mutex::new(HashMap::new()),
                catalogues: Mutex::new(HashMap::new()),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_http_test(
        http: reqwest::Client,
        max_response_bytes: usize,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            inner: Arc::new(AddressClientInner {
                http,
                clock,
                max_response_bytes: max_response_bytes.max(1),
                allow_http_for_tests: true,
                watch_gate: Semaphore::new(1),
                watch_renewals: Mutex::new(HashMap::new()),
                catalogues: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub async fn fetch_city_candidates(
        &self,
        region_id: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, DataApiAddressError> {
        let source = resolve_source_id(region_id, options)?;
        let query = CatalogueQuery {
            path: "catalog/settlements",
            field: "settlements",
            source: &source,
            settlement: None,
            street: None,
        };
        let values = self.catalogue(query, options, cancel).await?;
        Ok(ValueCandidatesResult::ok(values))
    }

    pub async fn fetch_street_candidates(
        &self,
        region_id: &str,
        include_city: bool,
        city: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, DataApiAddressError> {
        let source = resolve_source_id(region_id, options)?;
        if include_city && city.trim().is_empty() {
            return Ok(ValueCandidatesResult::failed("Оберіть населений пункт."));
        }
        let settlement = if include_city { city } else { "" };
        // A literal empty street is a real supplier key for some regional settlements.
        let query = CatalogueQuery {
            path: "catalog/streets",
            field: "streets",
            source: &source,
            settlement: Some(settlement),
            street: None,
        };
        let values = self.catalogue(query, options, cancel).await?;
        Ok(ValueCandidatesResult::ok_raw(values))
    }

    pub async fn fetch_street_catalog(
        &self,
        region_id: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<StreetCatalogResult, DataApiAddressError> {
        let cities = self
            .fetch_city_candidates(region_id, options, cancel)
            .await?;
        let mut result: HashMap<String, Vec<String>> = HashMap::new();
        let city_list: Vec<String> = if cities.values.is_empty() {
            vec![String::new()]
        } else {
            cities.values
        };
        for city in city_list {
            let streets = self
                .fetch_street_candidates(region_id, !city.is_empty(), &city, options, cancel)
                .await?;
            if !streets.success {
                return Ok(StreetCatalogResult::failed(
                    streets
                        .error
                        .unwrap_or_else(|| "Довідник ще не отримано.".to_string()),
                ));
            }
            result.insert(city, streets.values);
        }
        Ok(StreetCatalogResult::ok(result))
    }

    pub async fn fetch_house_candidates(
        &self,
        region_id: &str,
        include_city: bool,
        city: &str,
        street: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<HouseCandidatesResult, DataApiAddressError> {
        let source = resolve_source_id(region_id, options)?;
        let settlement = if include_city { city } else { "" };
        if include_city && city.trim().is_empty() {
            return Ok(HouseCandidatesResult::failed("Оберіть населений пункт."));
        }
        validate_address(settlement, street)?;
        let query = CatalogueQuery {
            path: "catalog/buildings",
            field: "buildings",
            source: &source,
            settlement: Some(settlement),
            street: Some(street),
        };
        let outcome = self.catalogue(query, options, cancel).await;

        match outcome {
            Ok(houses) if houses.is_empty() => {
                self.ensure_street_watch(&source, settlement, street, options, cancel)
                    .await?;
                Err(DataApiAddressError::unavailable("collection_pending"))
            }
            Ok(houses) => Ok(HouseCandidatesResult::ok(houses)),
            Err(DataApiAddressError::Unavailable(err)) if err.code == "collection_pending" => {
                self.ensure_street_watch(&source, settlement, street, options, cancel)
                    .await?;
                Err(DataApiAddressError::Unavailable(err))
            }
            Err(err) => Err(err),
        }
    }

    pub async fn fetch_group_candidates(
        &self,
        region_id: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<GroupCandidatesResult, DataApiAddressError> {
        let source = resolve_source_id(region_id, options)?;
        let path = format!("sources/{}/schedule", encode_uri_component(&source));
        let response = self
            .inner
            .send(Method::GET, &path, None, options, cancel, false)
            .await?;
        require_identity(&response, &source, None, None)?;

        let groups = active_group_keys(&source, &response["fact"], &response["preset"]);
        if groups.is_empty() {
            return Err(DataApiAddressError::unavailable("schedule_pending"));
        }
        Ok(GroupCandidatesResult::ok(groups))
    }

    pub async fn resolve_address_group(
        &self,
        query: AddressGroupQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<AddressGroupResolutionResult, DataApiAddressError> {
        let source = resolve_source_id(query.region_id, options)?;
        let settlement = if query.include_city { query.city } else { "" };
        let street = query.street;
        let house = query.house;
        validate_address(settlement, street)?;
        if house.trim().is_empty() {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                "Оберіть будинок.",
            )));
        }

        let mut address_id: Option<String> = None;
        let query = CatalogueQuery {
            path: "addresses",
            field: "addresses",
            source: &source,
            settlement: Some(settlement),
            street: Some(street),
        };
        self.inner
            .read_pages(query, options, cancel, |item| {
                require_identity(item, &source, Some(settlement), Some(street))?;
                if required_string(item, "building")? != house {
                    return Ok(());
                }
                let value = required_string(item, "address_id")?;
                if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                    return Err(DataApiAddressUnavailableError::new("invalid_response"));
                }
                if let Some(existing) = address_id.as_deref() {
                    if existing != value {
                        return Err(DataApiAddressUnavailableError::new("invalid_response"));
                    }
                }
                address_id = Some(value.to_string());
                Ok(())
            })
            .await?;

        if let Some(ref addr_id) = address_id {
            let path = format!("states/{}", encode_uri_component(addr_id));
            let saved = self
                .inner
                .send(Method::GET, &path, None, options, cancel, false)
                .await?;
            require_identity(&saved, &source, Some(settlement), Some(street))?;
            if required_string(&saved, "building")? != house
                || required_string(&saved, "address_id")? != addr_id.as_str()
            {
                return Err(DataApiAddressError::unavailable("invalid_response"));
            }
            if let Some(found) = group_from_state(&saved, &source, settlement, street, house)? {
                return Ok(found);
            }
        }

        // Since 21.11.2026 the API keeps states of subscribed houses only and a street watch
        // starts no collection. A new house gets its lines from the live building-state lookup.
        let (live, pending) = self
            .try_live_building_group(&source, settlement, street, house, options, cancel)
            .await?;
        if let Some(found) = live {
            return Ok(found);
        }
        if pending {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                "Постачальник ще відповідає. Спробуйте ще раз за хвилину.",
            )));
        }

        self.ensure_street_watch(&source, settlement, street, options, cancel)
            .await?;
        Ok(AddressGroupResolutionResult::not_resolved(Some(
            if address_id.is_none() {
                "Дані будинку ще збираються. Спробуйте пізніше."
            } else {
                "Постачальник ще не підтвердив чергу будинку. Спробуйте пізніше."
            },
        )))
    }

    async fn try_live_building_group(
        &self,
        source: &str,
        settlement: &str,
        street: &str,
        house: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<(Option<AddressGroupResolutionResult>, bool), DataApiAddressError> {
        let query = build_query_string([
            ("source_id", source),
            ("settlement", settlement),
            ("street", street),
            ("building", house),
        ]);
        let path = format!("catalog/building-state?{query}");
        let response = match self
            .inner
            .send(Method::GET, &path, None, options, cancel, true)
            .await
        {
            Ok(resp) => resp,
            Err(DataApiAddressError::Unavailable(_)) => {
                // Full-cache profile (409), an older API (404), an unlisted house or a provider gap:
                // keep the saved-state behaviour and its temporary street demand.
                return Ok((None, false));
            }
            Err(DataApiAddressError::Canceled) => return Err(DataApiAddressError::Canceled),
        };

        if optional_string(&response, "code") == Some("collection_pending") {
            return Ok((None, true));
        }
        require_identity(&response, source, Some(settlement), Some(street))?;
        if required_string(&response, "building")? != house {
            return Err(DataApiAddressError::unavailable("invalid_response"));
        }
        let resolved = group_from_state(&response, source, settlement, street, house)?;
        Ok((resolved, false))
    }

    async fn catalogue(
        &self,
        query: CatalogueQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, DataApiAddressError> {
        let token_hash = sha256_upper_hex(options.data_api_service_token.as_bytes());
        let key = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            options.data_api_base_url,
            token_hash,
            query.path,
            query.source,
            query.settlement.unwrap_or(""),
            query.street.unwrap_or("")
        );

        let mut rx = {
            let mut guard = self.inner.catalogues.lock();
            let now = self.inner.clock.now_utc();
            let reuse = guard.get(&key).and_then(|cached| {
                if cached.expires_at <= now {
                    return None;
                }
                let state = cached.rx.borrow();
                match state.as_ref() {
                    None | Some(Ok(_)) => Some(cached.rx.clone()),
                    Some(Err(_)) => None,
                }
            });

            if let Some(existing_rx) = reuse {
                existing_rx
            } else {
                let stale_keys: Vec<String> = guard
                    .iter()
                    .filter(|(_, entry)| entry.expires_at <= now && entry.rx.borrow().is_some())
                    .map(|(k, _)| k.clone())
                    .collect();
                for stale in stale_keys {
                    guard.remove(&stale);
                }

                if guard.len() >= CATALOGUE_CACHE_MAX_ENTRIES {
                    let removable = guard
                        .iter()
                        .filter(|(_, entry)| entry.rx.borrow().is_some())
                        .min_by_key(|(_, entry)| entry.expires_at)
                        .map(|(k, _)| k.clone());
                    match removable {
                        Some(k) => {
                            guard.remove(&k);
                        }
                        None => return Err(DataApiAddressError::unavailable("service_busy")),
                    }
                }

                let (tx, rx) = watch::channel(None);
                let inner = Arc::clone(&self.inner);
                let path_owned = query.path.to_string();
                let field_owned = query.field.to_string();
                let source_owned = query.source.to_string();
                let settlement_owned = query.settlement.map(ToString::to_string);
                let street_owned = query.street.map(ToString::to_string);
                let options_owned = options.clone();

                // Shared in-flight reads have their own deadline; one disconnected browser cannot cancel another.
                tokio::spawn(async move {
                    let owned_query = CatalogueQuery {
                        path: &path_owned,
                        field: &field_owned,
                        source: &source_owned,
                        settlement: settlement_owned.as_deref(),
                        street: street_owned.as_deref(),
                    };
                    let outcome = inner.read_catalogue(owned_query, &options_owned).await;
                    let _ = tx.send(Some(outcome));
                });

                guard.insert(
                    key,
                    CachedCatalogue {
                        rx: rx.clone(),
                        expires_at: now + chrono::Duration::seconds(CATALOGUE_CACHE_TTL_SECS),
                    },
                );
                rx
            }
        };

        loop {
            if let Some(result) = rx.borrow().as_ref() {
                return result.clone().map_err(DataApiAddressError::Unavailable);
            }
            if cancel.is_cancelled() {
                return Err(DataApiAddressError::Canceled);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DataApiAddressError::Canceled),
                changed = rx.changed() => {
                    if changed.is_err() {
                        if let Some(result) = rx.borrow().as_ref() {
                            return result.clone().map_err(DataApiAddressError::Unavailable);
                        }
                        return Err(DataApiAddressError::unavailable("service_unavailable"));
                    }
                }
            }
        }
    }

    async fn ensure_street_watch(
        &self,
        source: &str,
        settlement: &str,
        street: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<(), DataApiAddressError> {
        let token_hash = sha256_upper_hex(options.data_api_service_token.as_bytes());
        let key = format!(
            "{}\n{}\n{}\n{}\n{}",
            options.data_api_base_url, token_hash, source, settlement, street
        );
        let timeout_secs =
            u64::try_from(options.data_api_timeout_seconds.clamp(1, 30)).unwrap_or(15);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DataApiAddressError::Canceled),
            _ = tokio::time::sleep_until(deadline) => return Err(DataApiAddressError::unavailable("timeout")),
            permit = self.inner.watch_gate.acquire() => {
                permit.map_err(|_| DataApiAddressError::unavailable("service_unavailable"))?
            }
        };

        let now = self.inner.clock.now_utc();
        {
            let renewals = self.inner.watch_renewals.lock();
            if let Some(&renewal_until) = renewals.get(&key) {
                if renewal_until > now {
                    return Ok(());
                }
            }
        }

        let body = json!({
            "watches": [{
                "source_id": source,
                "settlement": settlement,
                "street": street,
            }],
            "replace": false,
            "ttl_seconds": WATCH_TTL_SECONDS,
        });

        let response = self
            .inner
            .send_with_deadline(
                SendRequest {
                    method: Method::POST,
                    path: "watches",
                    body: Some(&body),
                    allow_pending: true,
                },
                options,
                cancel,
                deadline,
            )
            .await?;

        let reads_use_cache = response
            .get("reads_use_cache")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let collection = required_string(&response, "collection")?;
        let watches = response
            .get("watches")
            .and_then(Value::as_array)
            .ok_or_else(|| DataApiAddressUnavailableError::new("invalid_response"))?;

        let matched = watches.iter().any(|item| {
            item.is_object()
                && optional_string(item, "source_id") == Some(source)
                && optional_string(item, "settlement") == Some(settlement)
                && optional_string(item, "street") == Some(street)
        });

        if !reads_use_cache || collection != "background" || !matched {
            return Err(DataApiAddressError::unavailable("invalid_response"));
        }

        let now = self.inner.clock.now_utc();
        let mut renewals = self.inner.watch_renewals.lock();
        renewals.retain(|_, &mut expires| expires > now);
        if renewals.len() >= WATCH_RENEWAL_MAX_ENTRIES {
            if let Some(oldest_key) = renewals
                .iter()
                .min_by_key(|(_, &expires)| expires)
                .map(|(k, _)| k.clone())
            {
                renewals.remove(&oldest_key);
            }
        }
        renewals.insert(key, now + chrono::Duration::seconds(WATCH_RENEWAL_TTL_SECS));
        Ok(())
    }
}

impl AddressClientInner {
    async fn read_catalogue(
        &self,
        query: CatalogueQuery<'_>,
        options: &TelegramAddressWebAppOptions,
    ) -> CatalogueOutcome {
        let mut seen: HashSet<String> = HashSet::new();
        let mut values: Vec<String> = Vec::new();
        let never_cancel = CancellationToken::new();
        let field = query.field;
        let source = query.source;
        let settlement = query.settlement;
        self.read_pages(query, options, &never_cancel, |item| {
            let s = item
                .as_str()
                .ok_or_else(|| DataApiAddressUnavailableError::new("invalid_response"))?;
            let regional_empty_street = field == "streets"
                && source != "dtek-kyiv"
                && settlement.is_some_and(|st| !st.trim().is_empty())
                && s.is_empty();
            if (!regional_empty_street && s.trim().is_empty()) || s.chars().any(char::is_control) {
                return Err(DataApiAddressUnavailableError::new("invalid_response"));
            }
            if seen.insert(s.to_string()) {
                values.push(s.to_string());
            }
            Ok(())
        })
        .await
        .map_err(|err| match err {
            DataApiAddressError::Unavailable(u) => u,
            DataApiAddressError::Canceled => DataApiAddressUnavailableError::new("timeout"),
        })?;

        values.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        Ok(values)
    }

    async fn read_pages<F>(
        &self,
        query: CatalogueQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
        mut consume: F,
    ) -> Result<(), DataApiAddressError>
    where
        F: FnMut(&Value) -> Result<(), DataApiAddressUnavailableError>,
    {
        let timeout_secs =
            u64::try_from(options.data_api_timeout_seconds.clamp(1, 30)).unwrap_or(15);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let mut revision: Option<String> = None;
        let mut offset: i32 = 0;

        while offset <= 100_000 {
            let offset_str = offset.to_string();
            let mut query_pairs: Vec<(&str, &str)> = vec![
                ("source_id", query.source),
                ("limit", "100"),
                ("offset", &offset_str),
            ];
            if let Some(st) = query.settlement {
                query_pairs.push(("settlement", st));
            }
            if let Some(strt) = query.street {
                query_pairs.push(("street", strt));
            }
            let full_path = format!("{}?{}", query.path, build_query_string(query_pairs));
            let response = self
                .send_with_deadline(
                    SendRequest {
                        method: Method::GET,
                        path: &full_path,
                        body: None,
                        allow_pending: false,
                    },
                    options,
                    cancel,
                    deadline,
                )
                .await?;

            if query.path != "addresses" {
                require_identity(&response, query.source, query.settlement, query.street)?;
            }

            if let Some(current_rev) = response.get("catalog_revision") {
                let raw_rev = serde_json::to_string(current_rev)
                    .map_err(|_| DataApiAddressError::unavailable("invalid_response"))?;
                if let Some(prev) = revision.as_deref() {
                    if prev != raw_rev {
                        return Err(DataApiAddressError::unavailable("catalog_changed"));
                    }
                }
                revision = Some(raw_rev);
            }

            let values = response
                .get(query.field)
                .and_then(Value::as_array)
                .ok_or_else(|| DataApiAddressError::unavailable("invalid_response"))?;
            if values.len() > 100 {
                return Err(DataApiAddressError::unavailable("invalid_response"));
            }

            let total = response
                .get("total")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .filter(|&v| v >= 0)
                .ok_or_else(|| DataApiAddressError::unavailable("invalid_response"))?;

            let next = response
                .get("next_offset")
                .ok_or_else(|| DataApiAddressError::unavailable("invalid_response"))?;

            for item in values {
                consume(item)?;
            }

            let values_len = i32::try_from(values.len())
                .map_err(|_| DataApiAddressError::unavailable("invalid_response"))?;

            if next.is_null() {
                if offset.checked_add(values_len) != Some(total) {
                    return Err(DataApiAddressError::unavailable("invalid_response"));
                }
                return Ok(());
            }

            let next_offset = next
                .as_i64()
                .and_then(|v| i32::try_from(v).ok())
                .ok_or_else(|| DataApiAddressError::unavailable("invalid_response"))?;

            if offset.checked_add(100) != Some(next_offset)
                || values_len != 100
                || next_offset >= total
            {
                return Err(DataApiAddressError::unavailable("invalid_response"));
            }

            offset = next_offset;
        }

        Err(DataApiAddressError::unavailable("invalid_response"))
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
        allow_pending: bool,
    ) -> Result<Value, DataApiAddressError> {
        let timeout_secs =
            u64::try_from(options.data_api_timeout_seconds.clamp(1, 30)).unwrap_or(15);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        self.send_with_deadline(
            SendRequest {
                method,
                path,
                body,
                allow_pending,
            },
            options,
            cancel,
            deadline,
        )
        .await
    }

    async fn send_with_deadline(
        &self,
        request: SendRequest<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<Value, DataApiAddressError> {
        let base_url = validate_configuration(options, self.allow_http_for_tests)?;
        let full_rel = format!("{API_PREFIX}{}", request.path);
        let url = base_url
            .join(&full_rel)
            .map_err(|_| DataApiAddressError::unavailable("configuration_invalid"))?;

        let mut req = self
            .http
            .request(request.method, url)
            .header(
                AUTHORIZATION,
                format!("Bearer {}", options.data_api_service_token),
            )
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header(ACCEPT, "application/json");

        if let Some(payload) = request.body {
            let encoded = serde_json::to_vec(payload)
                .map_err(|_| DataApiAddressError::unavailable("invalid_response"))?;
            req = req
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(encoded);
        }

        if cancel.is_cancelled() {
            return Err(DataApiAddressError::Canceled);
        }

        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DataApiAddressError::Canceled),
            _ = tokio::time::sleep_until(deadline) => return Err(DataApiAddressError::unavailable("timeout")),
            res = req.send() => match res {
                Ok(resp) => resp,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(DataApiAddressError::Canceled);
                    }
                    if err.is_timeout() {
                        return Err(DataApiAddressError::unavailable("timeout"));
                    }
                    return Err(DataApiAddressError::unavailable("service_unavailable"));
                }
            }
        };

        let status = response.status();
        if status.is_redirection() {
            return Err(DataApiAddressError::unavailable("redirect_rejected"));
        }

        let bytes = read_bounded_body(response, self.max_response_bytes, cancel, Some(deadline))
            .await
            .map_err(|err| match err {
                BoundedReadError::TooLarge => {
                    DataApiAddressError::unavailable("response_too_large")
                }
                BoundedReadError::Canceled => DataApiAddressError::Canceled,
                BoundedReadError::Timeout => DataApiAddressError::unavailable("timeout"),
                BoundedReadError::Transport => {
                    DataApiAddressError::unavailable("service_unavailable")
                }
            })?;

        let parsed = parse_json_bounded(&bytes, JSON_MAX_DEPTH)
            .ok_or_else(|| DataApiAddressError::unavailable("invalid_response"))?;
        if !parsed.is_object() {
            return Err(DataApiAddressError::unavailable("invalid_response"));
        }

        if status == StatusCode::ACCEPTED && !request.allow_pending {
            return Err(DataApiAddressError::unavailable("collection_pending"));
        }

        if !status.is_success() {
            let mut code = if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN
            {
                "service_access_changed"
            } else if status == StatusCode::NOT_FOUND {
                "not_found"
            } else {
                "service_unavailable"
            };

            if let Some(detail_code) = parsed
                .get("detail")
                .and_then(Value::as_object)
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
            {
                if matches!(
                    detail_code,
                    "catalog_pending"
                        | "collection_pending"
                        | "schedule_pending"
                        | "street_not_found"
                        | "watch_limit_reached"
                ) {
                    code = detail_code;
                }
            }
            return Err(DataApiAddressError::unavailable(code));
        }

        Ok(parsed)
    }
}

fn group_from_state(
    response: &Value,
    source: &str,
    settlement: &str,
    street: &str,
    house: &str,
) -> Result<Option<AddressGroupResolutionResult>, DataApiAddressUnavailableError> {
    let state = response
        .get("state")
        .ok_or_else(|| DataApiAddressUnavailableError::new("invalid_response"))?;
    if !state.is_object() && !state.is_null() {
        return Err(DataApiAddressUnavailableError::new("invalid_response"));
    }

    let mut resolved_lines: Vec<AddressLineResolution> = Vec::new();
    if state.is_object() {
        let address = required_object(state, "address")?;
        require_identity(address, source, Some(settlement), Some(street))?;
        if required_string(address, "building")? != house {
            return Err(DataApiAddressUnavailableError::new("invalid_response"));
        }

        if let Some(lines) = state.get("lines").and_then(Value::as_array) {
            let mut idx: usize = 1;
            for line in lines {
                if let Some(group_str) = optional_string(line, "group") {
                    if is_valid_group(group_str) {
                        let id = optional_string(line, "id")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| idx.to_string());
                        let label = optional_string(line, "label")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("Лінія {idx}"));
                        let suffix = group_str.strip_prefix("GPV").unwrap_or(group_str);
                        let group_name = optional_string(line, "group_name")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("Група {suffix}"));
                        resolved_lines.push(AddressLineResolution {
                            id,
                            label,
                            group_key: group_str.to_string(),
                            group_label: group_name,
                        });
                        idx += 1;
                    }
                }
            }
        }
    }

    if resolved_lines.len() > 1 {
        return Ok(Some(AddressGroupResolutionResult::found_multiple_lines(
            resolved_lines,
        )));
    }
    if let Some(single) = resolved_lines.first() {
        return Ok(Some(AddressGroupResolutionResult::found(
            single.group_key.clone(),
            single.group_label.clone(),
            Some(resolved_lines),
        )));
    }

    if let Some(hints) = response
        .get("schedule_fallback")
        .and_then(Value::as_object)
        .and_then(|fb| fb.get("groups"))
        .and_then(Value::as_array)
    {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut references: Vec<&str> = Vec::new();
        for item in hints {
            if let Some(g) = item.as_str() {
                if is_valid_group(g) && seen.insert(g) {
                    references.push(g);
                }
            }
        }

        if let [group] = references.as_slice() {
            let suffix = group.strip_prefix("GPV").unwrap_or(group);
            let group_label = format!("Група {suffix} (потребує підтвердження ДТЕК)");
            let fallback_line = AddressLineResolution {
                id: "1".to_string(),
                label: "Лінія 1".to_string(),
                group_key: (*group).to_string(),
                group_label: group_label.clone(),
            };
            return Ok(Some(AddressGroupResolutionResult::found(
                *group,
                group_label,
                Some(vec![fallback_line]),
            )));
        }
        if references.len() > 1 {
            let fallback_lines: Vec<AddressLineResolution> = references
                .into_iter()
                .enumerate()
                .map(|(i, g)| {
                    let suffix = g.strip_prefix("GPV").unwrap_or(g);
                    AddressLineResolution {
                        id: (i + 1).to_string(),
                        label: format!("Лінія {}", i + 1),
                        group_key: g.to_string(),
                        group_label: format!("Група {suffix} (потребує підтвердження ДТЕК)"),
                    }
                })
                .collect();
            return Ok(Some(AddressGroupResolutionResult::found_multiple_lines(
                fallback_lines,
            )));
        }
    }

    Ok(None)
}

fn validate_configuration(
    options: &TelegramAddressWebAppOptions,
    allow_http_for_tests: bool,
) -> Result<Url, DataApiAddressUnavailableError> {
    let raw_url = options.data_api_base_url.as_str();
    if raw_url.chars().any(char::is_whitespace) || raw_url.contains(['\\', '?', '#']) {
        return Err(DataApiAddressUnavailableError::new("configuration_invalid"));
    }
    let parsed = Url::parse(raw_url)
        .map_err(|_| DataApiAddressUnavailableError::new("configuration_invalid"))?;
    let scheme_ok =
        parsed.scheme() == "https" || (allow_http_for_tests && parsed.scheme() == "http");
    if !scheme_ok
        || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(DataApiAddressUnavailableError::new("configuration_invalid"));
    }

    let token_ok = TOKEN_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&options.data_api_service_token));
    if !token_ok {
        return Err(DataApiAddressUnavailableError::new("configuration_invalid"));
    }

    let normalized = format!("{}/", parsed.as_str().trim_end_matches('/'));
    Url::parse(&normalized)
        .map_err(|_| DataApiAddressUnavailableError::new("configuration_invalid"))
}

fn resolve_source_id(
    region_id: &str,
    options: &TelegramAddressWebAppOptions,
) -> Result<String, DataApiAddressUnavailableError> {
    let source = options
        .data_api_source_ids
        .get(region_id)
        .or_else(|| {
            options
                .data_api_source_ids
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
                .map(|(_, v)| v)
        })
        .map(String::as_str);

    let Some(source) = source else {
        return Err(DataApiAddressUnavailableError::new("source_not_available"));
    };
    if source.trim().is_empty()
        || source.len() > 64
        || source
            .chars()
            .any(|c| !c.is_ascii_alphanumeric() && c != '-')
    {
        return Err(DataApiAddressUnavailableError::new("source_not_available"));
    }
    Ok(source.to_string())
}

fn validate_address(settlement: &str, street: &str) -> Result<(), DataApiAddressUnavailableError> {
    if settlement.len() > 256
        || street.len() > 256
        || settlement.chars().any(char::is_control)
        || street.chars().any(char::is_control)
        || (settlement.trim().is_empty() && street.trim().is_empty())
    {
        return Err(DataApiAddressUnavailableError::new("invalid_address"));
    }
    Ok(())
}

fn is_valid_group(value: &str) -> bool {
    GROUP_RE.as_ref().is_some_and(|re| re.is_match(value))
}

fn required_object<'a>(
    value: &'a Value,
    name: &str,
) -> Result<&'a Value, DataApiAddressUnavailableError> {
    match value.get(name) {
        Some(child) if child.is_object() => Ok(child),
        _ => Err(DataApiAddressUnavailableError::new("invalid_response")),
    }
}

fn required_string<'a>(
    value: &'a Value,
    name: &str,
) -> Result<&'a str, DataApiAddressUnavailableError> {
    optional_string(value, name)
        .ok_or_else(|| DataApiAddressUnavailableError::new("invalid_response"))
}

fn optional_string<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.as_object()?.get(name)?.as_str()
}

fn require_identity(
    item: &Value,
    source: &str,
    settlement: Option<&str>,
    street: Option<&str>,
) -> Result<(), DataApiAddressUnavailableError> {
    if required_string(item, "source_id")? != source {
        return Err(DataApiAddressUnavailableError::new("invalid_response"));
    }
    if let Some(expected_settlement) = settlement {
        if required_string(item, "settlement")? != expected_settlement {
            return Err(DataApiAddressUnavailableError::new("invalid_response"));
        }
    }
    if let Some(expected_street) = street {
        if required_string(item, "street")? != expected_street {
            return Err(DataApiAddressUnavailableError::new("invalid_response"));
        }
    }
    Ok(())
}

fn normalize_candidate_list<I, S>(values: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        let s = raw.into();
        if s.trim().is_empty() {
            continue;
        }
        if !out
            .iter()
            .any(|existing| ordinal_ignore_case_eq(existing, &s))
        {
            out.push(s);
        }
    }
    out.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;

    const TEST_TOKEN: &str = "dtek_service_abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
    const TEST_STREET: &str = "вул. Здолбунівська /?=&";
    const TEST_HOUSE: &str = "9-Б/1";

    fn test_options(base_url: &str) -> TelegramAddressWebAppOptions {
        TelegramAddressWebAppOptions {
            data_api_base_url: base_url.to_string(),
            data_api_service_token: TEST_TOKEN.to_string(),
            data_api_timeout_seconds: 5,
            ..TelegramAddressWebAppOptions::default()
        }
    }

    fn no_redirect_http() -> anyhow::Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?)
    }

    #[tokio::test]
    async fn invalid_configuration_rejects_before_network_and_never_echoes_secret(
    ) -> anyhow::Result<()> {
        let client = DataApiAddressClient::with_http_client(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let cancel = CancellationToken::new();

        for bad_url in [
            "http://example.invalid",
            "https://user:password@example.invalid",
            "https://example.invalid/?token=secret",
            "https://example.invalid/#secret",
            "https://example.invalid\\path",
            "https://example.invalid/ path",
        ] {
            let opts = test_options(bad_url);
            let err = client
                .fetch_city_candidates("kyiv", &opts, &cancel)
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("expected error for {bad_url}"))?;
            assert_eq!(err.code(), Some("configuration_invalid"));
            let rendered = err.to_string();
            assert!(!rendered.contains(TEST_TOKEN));
            assert!(!rendered.contains(bad_url));
        }

        for bad_token in [
            "",
            "secret",
            "dtek_service_abcdefghijklmnopqrstuvwxyz0123456789ABCDEF!",
        ] {
            let mut opts = test_options("https://example.invalid");
            opts.data_api_service_token = bad_token.to_string();
            let err = client
                .fetch_city_candidates("kyiv", &opts, &cancel)
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("expected error for bad token"))?;
            assert_eq!(err.code(), Some("configuration_invalid"));
            if !bad_token.is_empty() {
                assert!(!err.to_string().contains(bad_token));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn exact_supplier_keys_are_encoded_and_redirect_and_oversize_rejected(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/gateway/api/integrations/v1/catalog/buildings"))
            .and(header("authorization", format!("Bearer {TEST_TOKEN}")))
            .and(query_param("source_id", "dtek-kyiv"))
            .and(query_param("settlement", ""))
            .and(query_param("street", TEST_STREET))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": TEST_STREET,
                "buildings": [TEST_HOUSE],
                "total": 1,
                "next_offset": null,
                "catalog_revision": 5,
                "reads_use_cache": true
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&format!("{}/gateway", server.uri()));
        let cancel = CancellationToken::new();

        let res = client
            .fetch_house_candidates("kyiv", false, "ignored", TEST_STREET, &opts, &cancel)
            .await?;
        assert!(res.success);
        assert_eq!(res.houses, vec![TEST_HOUSE.to_string()]);

        // Redirect rejection
        let redirect_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/settlements"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "https://attacker.invalid/"),
            )
            .mount(&redirect_server)
            .await;
        let redir_opts = test_options(&redirect_server.uri());
        let err = client
            .fetch_city_candidates("kyiv", &redir_opts, &cancel)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected redirect rejection"))?;
        assert_eq!(err.code(), Some("redirect_rejected"));

        // Oversize body rejection
        let oversize_client =
            DataApiAddressClient::for_http_test(no_redirect_http()?, 64, SystemClock::shared());
        let oversize_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/settlements"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("{{\"pad\":\"{}\"}}", "x".repeat(128))),
            )
            .mount(&oversize_server)
            .await;
        let oversize_opts = test_options(&oversize_server.uri());
        let err = oversize_client
            .fetch_city_candidates("kyiv", &oversize_opts, &cancel)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected oversize rejection"))?;
        assert_eq!(err.code(), Some("response_too_large"));
        Ok(())
    }

    #[tokio::test]
    async fn pending_house_registers_watch_once_and_deduplicates() -> anyhow::Result<()> {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/buildings"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "code": "collection_pending",
                "reads_use_cache": true
            })))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/api/integrations/v1/watches"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "reads_use_cache": true,
                "collection": "background",
                "watches": [{
                    "id": "w1",
                    "source_id": "dtek-kyiv",
                    "settlement": "",
                    "street": TEST_STREET
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let cancel = CancellationToken::new();

        for _ in 0..2 {
            let err = client
                .fetch_house_candidates("kyiv", false, "", TEST_STREET, &opts, &cancel)
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("expected collection_pending"))?;
            assert_eq!(err.code(), Some("collection_pending"));
        }
        // Cache and watch keys must store hashed tokens, never the raw bearer token.
        {
            let cats = client.inner.catalogues.lock();
            assert!(!cats.is_empty());
            assert!(cats.keys().all(|k| !k.contains(TEST_TOKEN)));
            let watches = client.inner.watch_renewals.lock();
            assert!(!watches.is_empty());
            assert!(watches.keys().all(|k| !k.contains(TEST_TOKEN)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_readers_share_single_flight_and_cancel_does_not_abort_shared_fetch(
    ) -> anyhow::Result<()> {
        struct DelayedOnce {
            hits: Arc<AtomicUsize>,
            entered: Arc<tokio::sync::Notify>,
        }

        impl Respond for DelayedOnce {
            fn respond(&self, _request: &Request) -> ResponseTemplate {
                self.hits.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_waiters();
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(120))
                    .set_body_json(json!({
                        "source_id": "dtek-kyiv",
                        "settlements": ["Київ"],
                        "total": 1,
                        "next_offset": null,
                        "catalog_revision": 1
                    }))
            }
        }

        let server = MockServer::start().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());

        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/settlements"))
            .respond_with(DelayedOnce {
                hits: Arc::clone(&hits),
                entered: Arc::clone(&entered),
            })
            .mount(&server)
            .await;

        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let first_cancel = CancellationToken::new();
        let second_cancel = CancellationToken::new();

        let c1 = client.clone();
        let o1 = opts.clone();
        let fc1 = first_cancel.clone();
        let first_task =
            tokio::spawn(async move { c1.fetch_city_candidates("kyiv", &o1, &fc1).await });

        entered.notified().await;

        let c2 = client.clone();
        let o2 = opts.clone();
        let sc2 = second_cancel.clone();
        let second_task =
            tokio::spawn(async move { c2.fetch_city_candidates("kyiv", &o2, &sc2).await });

        tokio::time::sleep(Duration::from_millis(10)).await;
        first_cancel.cancel();

        let first_res = first_task.await?;
        assert!(matches!(first_res, Err(DataApiAddressError::Canceled)));

        let second_res = second_task.await??;
        assert_eq!(second_res.values, vec!["Київ".to_string()]);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn resolve_address_group_uses_live_building_state_for_unsubscribed_house(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/addresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "addresses": [],
                "total": 0,
                "next_offset": null
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/building-state"))
            .and(query_param("source_id", "dtek-kyiv"))
            .and(query_param("settlement", ""))
            .and(query_param("street", TEST_STREET))
            .and(query_param("building", TEST_HOUSE))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": TEST_STREET,
                "building": TEST_HOUSE,
                "state": {
                    "address": {
                        "source_id": "dtek-kyiv",
                        "settlement": "",
                        "street": TEST_STREET,
                        "building": TEST_HOUSE
                    },
                    "lines": [
                        { "id": "1", "label": "Лінія 1", "group": "GPV3.2", "group_name": "Черга 3.2" }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let cancel = CancellationToken::new();

        let res = client
            .resolve_address_group(
                AddressGroupQuery {
                    region_id: "kyiv",
                    include_city: false,
                    city: "",
                    street: TEST_STREET,
                    house: TEST_HOUSE,
                },
                &opts,
                &cancel,
            )
            .await?;
        assert!(res.resolved);
        assert_eq!(res.group_key.as_deref(), Some("GPV3.2"));
        assert_eq!(res.group_label.as_deref(), Some("Черга 3.2"));
        assert_eq!(res.lines.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn fetch_group_candidates_sorts_numerically_and_filters_invalid() -> anyhow::Result<()> {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(
                "/api/integrations/v1/sources/dtek-kyiv-oblast/schedule",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv-oblast",
                "preset": {
                    "sch_names": {
                        "GPV10.1": "10.1",
                        "GPV9.2": "9.2",
                        "not-a-group": "x"
                    }
                },
                "fact": {
                    "data": {
                        "123": {
                            "GPV2.1": {"1": "yes"},
                            "GPV1.2": {"1": "no"},
                            "GPV10.1": {"1": "yes"},
                            "GPV9.2": {},
                            "not-a-group": {"1": "no"}
                        },
                        "124": {
                            "GPV1.10": {"1": "yes"},
                            "GPV2.1": {"1": "no"},
                            "GPV3.1": null
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let cancel = CancellationToken::new();

        let res = client
            .fetch_group_candidates("kyiv_obl", &opts, &cancel)
            .await?;
        assert!(res.success);
        assert_eq!(
            res.group_keys,
            vec!["GPV1.2", "GPV1.10", "GPV2.1", "GPV10.1"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn fetch_group_candidates_uses_published_kyiv_and_dnipro_groups() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let cancel = CancellationToken::new();
        for (region, active, total) in [("kyiv", 60, 120), ("dnipro", 18, 48)] {
            let source = format!("dtek-{region}");
            let mut names = json!({});
            for n in 1..=total / 2 {
                for suffix in [1, 2] {
                    names[format!("GPV{n}.{suffix}")] = json!(format!("{n}.{suffix}"));
                }
            }
            let expected: Vec<_> = (1..=active).map(|n| format!("GPV{n}.1")).collect();
            let mut day = json!({"GPV1.2": {}, "GPV1001.1": {}});
            for key in &expected {
                for hour in 1..=24 {
                    day[key][hour.to_string()] = json!("yes");
                }
            }
            Mock::given(method("GET"))
                .and(path(format!(
                    "/api/integrations/v1/sources/{source}/schedule"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "source_id": source,
                    "preset": {"sch_names": names},
                    "fact": {"data": {"123": day}}
                })))
                .mount(&server)
                .await;
            let result = client
                .fetch_group_candidates(region, &opts, &cancel)
                .await?;
            assert_eq!(result.group_keys, expected, "{region}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn fetch_group_candidates_empty_days_use_only_reliable_presets() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let cancel = CancellationToken::new();
        for (region, source, days) in [
            ("k", "dtek-kyiv", json!({"123": {"GPV2.1": {}}})),
            ("dnipro", "dtek-dnipro", json!({})),
            (
                "kyiv_obl",
                "dtek-kyiv-oblast",
                json!({"123": {"GPV2.1": {}}}),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/api/integrations/v1/sources/{source}/schedule"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "source_id": source,
                    "preset": {"sch_names": {"GPV1.2": "1.2", "bad": "x"}},
                    "fact": {"data": days}
                })))
                .mount(&server)
                .await;
            let result = client.fetch_group_candidates(region, &opts, &cancel).await;
            if region == "kyiv_obl" {
                assert_eq!(result?.group_keys, ["GPV1.2"]);
            } else {
                assert!(matches!(result, Err(DataApiAddressError::Unavailable(err))
                    if err.code == "schedule_pending"));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn schedule_fallback_and_catalog_revision_change_are_handled_strictly(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;

        // 1. Unconfirmed single schedule_fallback group
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/addresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "addresses": [{
                    "source_id": "dtek-kyiv",
                    "settlement": "",
                    "street": TEST_STREET,
                    "building": TEST_HOUSE,
                    "address_id": "exact"
                }],
                "total": 1,
                "next_offset": null
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/states/exact"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": TEST_STREET,
                "building": TEST_HOUSE,
                "address_id": "exact",
                "state": null,
                "schedule_fallback": {
                    "status": "schedule_pending",
                    "groups": ["GPV45.1"],
                    "group_confirmed": false
                }
            })))
            .mount(&server)
            .await;

        let client = DataApiAddressClient::for_http_test(
            no_redirect_http()?,
            MAXIMUM_RESPONSE_BYTES,
            SystemClock::shared(),
        );
        let opts = test_options(&server.uri());
        let cancel = CancellationToken::new();

        let fallback = client
            .resolve_address_group(
                AddressGroupQuery {
                    region_id: "kyiv",
                    include_city: false,
                    city: "",
                    street: TEST_STREET,
                    house: TEST_HOUSE,
                },
                &opts,
                &cancel,
            )
            .await?;
        assert!(fallback.resolved);
        assert_eq!(fallback.group_key.as_deref(), Some("GPV45.1"));
        assert!(fallback
            .group_label
            .as_deref()
            .is_some_and(|l| l.contains("потребує підтвердження ДТЕК")));

        // 2. Revision drift between pages fails with catalog_changed (no partial catalog)
        let page_server = MockServer::start().await;
        let page0_items: Vec<String> = (0..100).map(|i| format!("street {i}")).collect();
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/streets"))
            .and(query_param("offset", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "streets": page0_items,
                "total": 101,
                "next_offset": 100,
                "catalog_revision": 5
            })))
            .mount(&page_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/streets"))
            .and(query_param("offset", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "streets": ["street 100"],
                "total": 101,
                "next_offset": null,
                "catalog_revision": 6
            })))
            .mount(&page_server)
            .await;

        let page_opts = test_options(&page_server.uri());
        let err = client
            .fetch_street_candidates("kyiv", false, "", &page_opts, &cancel)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected catalog_changed"))?;
        assert_eq!(err.code(), Some("catalog_changed"));
        Ok(())
    }

    #[tokio::test]
    async fn read_catalogue_preserves_api_insertion_order_for_case_only_variants(
    ) -> anyhow::Result<()> {
        let server_lower_first = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/buildings"))
            .and(query_param("source_id", "dtek-kyiv"))
            .and(query_param("settlement", ""))
            .and(query_param("street", "вул. Тестова"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "вул. Тестова",
                "buildings": ["10а", "10А", "2", "10а"],
                "total": 4,
                "next_offset": null,
                "catalog_revision": 1
            })))
            .mount(&server_lower_first)
            .await;

        let server_upper_first = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/buildings"))
            .and(query_param("source_id", "dtek-kyiv"))
            .and(query_param("settlement", ""))
            .and(query_param("street", "вул. Тестова"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "вул. Тестова",
                "buildings": ["10А", "10а", "2"],
                "total": 3,
                "next_offset": null,
                "catalog_revision": 1
            })))
            .mount(&server_upper_first)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/catalog/streets"))
            .and(query_param("source_id", "dtek-kyiv"))
            .and(query_param("settlement", ""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "dtek-kyiv",
                "settlement": "",
                "streets": ["вул. Тестова", "вул. тестова", "вул. Абрикосова", "вул. Тестова"],
                "total": 4,
                "next_offset": null,
                "catalog_revision": 1
            })))
            .mount(&server_lower_first)
            .await;

        let opts_lower = test_options(&server_lower_first.uri());
        let opts_upper = test_options(&server_upper_first.uri());
        let cancel = CancellationToken::new();

        // Repeat with fresh clients/HashSets to verify zero HashSet-seed non-determinism.
        for _ in 0..20 {
            let client = DataApiAddressClient::for_http_test(
                no_redirect_http()?,
                MAXIMUM_RESPONSE_BYTES,
                SystemClock::shared(),
            );
            let houses_lower = client
                .fetch_house_candidates("kyiv", false, "", "вул. Тестова", &opts_lower, &cancel)
                .await?;
            assert_eq!(houses_lower.houses, vec!["10а", "2"]);

            let houses_upper = client
                .fetch_house_candidates("kyiv", false, "", "вул. Тестова", &opts_upper, &cancel)
                .await?;
            assert_eq!(houses_upper.houses, vec!["10А", "2"]);

            let streets = client
                .fetch_street_candidates("kyiv", false, "", &opts_lower, &cancel)
                .await?;
            assert_eq!(
                streets.values,
                vec!["вул. Абрикосова", "вул. Тестова", "вул. тестова"]
            );
        }

        Ok(())
    }
}
