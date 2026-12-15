use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use dtek_core::models::data_api::{
    DtekDataApiBootstrapRequest, DtekDataApiBootstrapResult, DtekDataApiBootstrapStatus,
    DtekDataApiBotMetadata, DtekDataApiBuildingsPage, DtekDataApiCatalogPresence,
    DtekDataApiImportRequest, DtekDataApiImportResult, DtekDataApiRegionSchedule,
    DtekDataApiScheduleSource, DtekDataApiSettlementsPage, DtekDataApiStreetWatch,
    DtekDataApiStreetsPage, DtekDataApiSubscription, DtekDataApiSubscriptionCreate,
    DtekDataApiSubscriptionCreateResult, DtekDataApiSubscriptionUpdate,
    DtekDataApiSubscriptionsPage, DtekDataApiTelegramStatusResult, DtekDataApiUser,
    DtekDataApiUserProfile,
};
use dtek_core::proxy::ProviderProxy;
use dtek_core::regions::{source_id_for_region, supports_address_collection, OE_OUTAGE_REGIONS};
use http::{Method, StatusCode};
use parking_lot::Mutex;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::clock::{Clock, SystemClock};
use crate::error::{DataApiClientError, DtekDataApiError, InvalidArgumentError};
use crate::http_util::{
    build_query_string, encode_uri_component, parse_json_bounded, parse_retry_after_headers,
    read_bounded_body, BoundedReadError,
};

pub const MAXIMUM_IMPORT_ADDRESSES: usize = 1000;
pub const MAXIMUM_IMPORT_EXTERNAL_IDS: usize = 5000;
pub const MAXIMUM_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const MAXIMUM_BOOTSTRAP_OWNERS: usize = 5000;
pub const MAXIMUM_BOOTSTRAP_ADDRESSES: usize = 10_000;
pub const MAXIMUM_BOOTSTRAP_BINDINGS: usize = 20_000;

const DATA_API_USER_AGENT: &str = "DTEK-OutagesBot/1.0";
const RUNTIME_PREFIX: &str = "api/integrations/v1/";
const MAX_SAFE_TELEGRAM_ID: i64 = 4_503_599_627_370_496; // 2^52
const JSON_MAX_DEPTH: usize = 32;

const DTEK_SOURCE_IDS: [&str; 5] = [
    "dtek-kyiv",
    "dtek-kyiv-oblast",
    "dtek-dnipro",
    "dtek-odesa",
    "dtek-donetsk",
];

const IMPORT_ISSUE_CODES: [&str; 8] = [
    "external_id_conflict",
    "source_not_allowed",
    "source_unavailable",
    "user_disabled",
    "mapping_conflict",
    "subscription_deleted",
    "address_limit_reached",
    "admin_collection_paused",
];

const RUNTIME_ERROR_CODES: [&str; 16] = [
    "user_disabled",
    "address_limit_reached",
    "admin_collection_paused",
    "catalog_pending",
    "collection_pending",
    "snapshot_pending",
    "schedule_pending",
    "state_pending",
    "source_unavailable",
    "watch_limit_reached",
    "street_not_found",
    "building_not_found",
    "bootstrap_conflict",
    "bootstrap_validation_failed",
    "bootstrap_too_large",
    "service_access_changed",
];

static SERVICE_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\Adtek_service_[A-Za-z0-9_-]{43}\z").ok());

static GPV_GROUP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\AGPV[1-9][0-9]*\.[1-9][0-9]*\z").ok());

static ISO_TIMESTAMP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,7})?(?:Z|[+-][0-9]{2}:[0-9]{2})\z",
    )
    .ok()
});

/// Pagination parameters for Data API catalog endpoints (`limit` in `1..=100`, `offset >= 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogPage {
    pub limit: i32,
    pub offset: i32,
}

impl Default for CatalogPage {
    fn default() -> Self {
        Self {
            limit: 100,
            offset: 0,
        }
    }
}

/// Numeric journal cursor returned by `/api/integrations/v1/telegram/changes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangeCursor {
    pub epoch: i64,
    pub regional: i64,
    pub address: i64,
}

/// Incremental change hint for a region or address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangeHint {
    pub target: String,
    pub version: i64,
    pub observed_at: Option<DateTime<Utc>>,
}

/// One page of changes from the central Data API change feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangePage {
    pub cursor: DataApiChangeCursor,
    pub reset: bool,
    pub regions: Vec<DataApiChangeHint>,
    pub addresses: Vec<DataApiChangeHint>,
}

struct RuntimeResponse {
    status: StatusCode,
    body: Value,
}

/// Central DTEK Data API HTTP client for bot worker operations.
///
/// Faithfully ports `DtekDataApiClient.cs`, `.Bootstrap.cs`, `.ChangeFeed.cs`, and `.Runtime.cs`:
/// - Routes via `ProviderProxy` (`no_proxy()` before explicit loopback proxy) with `redirect::Policy::none()`.
/// - Enforces HTTPS-only base URL without credentials, query, fragment, whitespace, or backslash.
/// - Validates `Bearer dtek_service_[A-Za-z0-9_-]{43}` token without ever echoing it in errors.
/// - Enforces streaming 8 MiB response size bound and JSON `MaxDepth <= 32` before parsing.
/// - Shares 429 `Retry-After` cooldown state across all endpoints.
pub struct DtekDataApiClient {
    http: reqwest::Client,
    base_url: Url,
    service_token: String,
    timeout: Duration,
    max_response_bytes: usize,
    clock: Arc<dyn Clock>,
    rate_limited_until: Mutex<Option<DateTime<Utc>>>,
    track_change_interests: AtomicBool,
}

impl std::fmt::Debug for DtekDataApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DtekDataApiClient")
            .field("base_url", &self.base_url.as_str())
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .field(
                "track_change_interests",
                &self.track_change_interests.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl DtekDataApiClient {
    /// Creates a production client routed through `ProviderProxy` with redirects disabled.
    pub fn create(
        base_url: &str,
        service_token: &str,
        timeout: Option<Duration>,
    ) -> Result<Self, anyhow::Error> {
        let http = ProviderProxy::create_reqwest_builder(false)?
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Self::with_http_client(
            http,
            base_url,
            service_token,
            MAXIMUM_RESPONSE_BYTES,
            timeout,
            SystemClock::shared(),
        )
        .map_err(Into::into)
    }

    /// Creates a client using an injected `reqwest::Client` (which MUST disable redirects).
    pub fn with_http_client(
        http: reqwest::Client,
        base_url: &str,
        service_token: &str,
        max_response_bytes: usize,
        timeout: Option<Duration>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, InvalidArgumentError> {
        let normalized_base = validate_base_url(base_url, false)?;
        Self::build_validated(
            http,
            normalized_base,
            service_token,
            max_response_bytes,
            timeout,
            clock,
        )
    }

    #[cfg(test)]
    pub(crate) fn for_http_test(
        http: reqwest::Client,
        base_url: &str,
        service_token: &str,
        max_response_bytes: usize,
        timeout: Option<Duration>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, InvalidArgumentError> {
        let normalized_base = validate_base_url(base_url, true)?;
        Self::build_validated(
            http,
            normalized_base,
            service_token,
            max_response_bytes,
            timeout,
            clock,
        )
    }

    fn build_validated(
        http: reqwest::Client,
        base_url: Url,
        service_token: &str,
        max_response_bytes: usize,
        timeout: Option<Duration>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, InvalidArgumentError> {
        if !is_valid_service_token(service_token) {
            return Err(InvalidArgumentError::new(
                "Service token has an invalid format.",
            ));
        }
        if max_response_bytes == 0 || max_response_bytes > MAXIMUM_RESPONSE_BYTES {
            return Err(InvalidArgumentError::new(
                "Response limit must be between 1 and 8388608 bytes.",
            ));
        }
        let resolved_timeout = timeout.unwrap_or(Duration::from_secs(30));
        if resolved_timeout.is_zero() || resolved_timeout > Duration::from_secs(600) {
            return Err(InvalidArgumentError::new(
                "Timeout must be positive and at most ten minutes.",
            ));
        }

        Ok(Self {
            http,
            base_url,
            service_token: service_token.to_owned(),
            timeout: resolved_timeout,
            max_response_bytes,
            clock,
            rate_limited_until: Mutex::new(None),
            track_change_interests: AtomicBool::new(false),
        })
    }

    pub fn source_id_for_region(region_id: &str) -> Option<&'static str> {
        source_id_for_region(region_id)
    }

    pub fn supports_address_collection(region_id: Option<&str>) -> bool {
        supports_address_collection(region_id)
    }

    pub fn set_track_change_interests(&self, enabled: bool) {
        self.track_change_interests
            .store(enabled, Ordering::Relaxed);
    }

    pub fn track_change_interests(&self) -> bool {
        self.track_change_interests.load(Ordering::Relaxed)
    }

    // ------------------------------------------------------------------------
    // Import & Telegram Status (`DtekDataApiClient.cs`)
    // ------------------------------------------------------------------------

    pub async fn import_subscriptions(
        &self,
        telegram_id: i64,
        request: &DtekDataApiImportRequest,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiImportResult, DataApiClientError> {
        validate_telegram_id(telegram_id)?;
        validate_import_request(request)?;
        let path = format!("api/integrations/v1/telegram/users/{telegram_id}/subscriptions/import");
        let result: DtekDataApiImportResult = self
            .send_migration_post(&path, request, true, cancel)
            .await?;

        if result.telegram_id != telegram_id
            || result.dry_run != request.dry_run
            || result.address_limit < 0
            || result.existing_address_count < 0
            || result.resulting_address_count < 0
            || result
                .issues
                .iter()
                .any(|issue| !IMPORT_ISSUE_CODES.contains(&issue.code.as_str()))
            || result.user_id.is_some_and(|uid| uid <= 0)
        {
            return Err(DtekDataApiError::invalid_response().into());
        }

        validate_import_result(request, &result)?;
        Ok(result)
    }

    pub async fn report_telegram_status(
        &self,
        telegram_id: i64,
        blocked: bool,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiTelegramStatusResult, DataApiClientError> {
        validate_telegram_id(telegram_id)?;
        let path = format!("api/integrations/v1/telegram/users/{telegram_id}/status");
        let payload = json!({ "blocked": blocked });
        let result: DtekDataApiTelegramStatusResult = self
            .send_migration_post(&path, &payload, false, cancel)
            .await?;

        if result.telegram_id != telegram_id
            || result.user_id <= 0
            || result.blocked != blocked
            || result.paused_subscriptions < 0
        {
            return Err(DtekDataApiError::invalid_response().into());
        }

        Ok(result)
    }

    // ------------------------------------------------------------------------
    // Bootstrap (`DtekDataApiClient.Bootstrap.cs`)
    // ------------------------------------------------------------------------

    pub async fn get_bootstrap(
        &self,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiBootstrapStatus, DataApiClientError> {
        let path = format!("{RUNTIME_PREFIX}telegram/bootstrap");
        let response = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        read_bootstrap_status(&response.body).map_err(Into::into)
    }

    pub async fn bootstrap_subscriptions(
        &self,
        request: &DtekDataApiBootstrapRequest,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiBootstrapStatus, DataApiClientError> {
        Self::validate_bootstrap_request(request)?;
        let path = format!("{RUNTIME_PREFIX}telegram/bootstrap");
        let response = self
            .send_runtime(Method::POST, &path, Some(request), false, false, cancel)
            .await?;
        let result = read_bootstrap_status(&response.body)?;
        Self::validate_bootstrap_snapshot(&result, request)?;
        Ok(result)
    }

    pub fn validate_bootstrap_snapshot(
        status: &DtekDataApiBootstrapStatus,
        request: &DtekDataApiBootstrapRequest,
    ) -> Result<(), DataApiClientError> {
        Self::validate_bootstrap_request(request)?;
        let expected_uuid = parse_strict_uuid_d(&request.bootstrap_id)
            .ok_or_else(DtekDataApiError::invalid_response)?;
        let actual_uuid = status
            .bootstrap_id
            .as_deref()
            .and_then(parse_strict_uuid_d)
            .ok_or_else(DtekDataApiError::invalid_response)?;
        let Some(result) = status.result.as_ref() else {
            return Err(DtekDataApiError::invalid_response().into());
        };
        if !status.completed
            || status.bot_id != Some(request.bot_id)
            || actual_uuid != expected_uuid
        {
            return Err(DtekDataApiError::invalid_response().into());
        }

        let expected: HashMap<i64, &Vec<dtek_core::models::data_api::DtekDataApiImportAddress>> =
            request
                .owners
                .iter()
                .map(|owner| (owner.telegram_id, &owner.addresses))
                .collect();
        let mut seen = HashSet::with_capacity(result.owners.len());
        for owner in &result.owners {
            let Some(original_addresses) = expected.get(&owner.telegram_id) else {
                return Err(DtekDataApiError::invalid_response().into());
            };
            if !seen.insert(owner.telegram_id)
                || owner.dry_run
                || !owner.can_apply
                || !owner.issues.is_empty()
                || owner.existing_address_count < 0
                || owner.resulting_address_count < owner.existing_address_count
                || owner.address_limit < owner.resulting_address_count
            {
                return Err(DtekDataApiError::invalid_response().into());
            }
            let owner_req = DtekDataApiImportRequest {
                dry_run: false,
                addresses: (*original_addresses).clone(),
            };
            validate_import_result(&owner_req, owner)?;
        }
        if seen.len() != expected.len() {
            return Err(DtekDataApiError::invalid_response().into());
        }
        validate_bootstrap_counts(result)?;
        Ok(())
    }

    pub fn validate_bootstrap_request(
        request: &DtekDataApiBootstrapRequest,
    ) -> Result<(), InvalidArgumentError> {
        validate_telegram_id(request.bot_id)?;
        if parse_strict_uuid_d(&request.bootstrap_id).is_none()
            || request.owners.len() > MAXIMUM_BOOTSTRAP_OWNERS
        {
            return Err(InvalidArgumentError::new(
                "An immutable bootstrap UUID and at most 5000 owners are required.",
            ));
        }

        let mut owners = HashSet::with_capacity(request.owners.len());
        let mut bindings: HashSet<&str> = HashSet::new();
        let mut address_count: usize = 0;

        for owner in &request.owners {
            validate_telegram_id(owner.telegram_id)?;
            if !owners.insert(owner.telegram_id) {
                return Err(InvalidArgumentError::new(
                    "Bootstrap owner IDs must be unique.",
                ));
            }
            let import_req = DtekDataApiImportRequest {
                dry_run: false,
                addresses: owner.addresses.clone(),
            };
            validate_import_request(&import_req)?;
            address_count = address_count.saturating_add(owner.addresses.len());
            if address_count > MAXIMUM_BOOTSTRAP_ADDRESSES {
                return Err(InvalidArgumentError::new(
                    "Bootstrap allows at most 10000 personal addresses.",
                ));
            }
            for address in &owner.addresses {
                if address.external_ids.len() > 1000 {
                    return Err(InvalidArgumentError::new(
                        "An address allows at most 1000 legacy IDs.",
                    ));
                }
                for id in &address.external_ids {
                    if !bindings.insert(id.as_str()) || bindings.len() > MAXIMUM_BOOTSTRAP_BINDINGS
                    {
                        return Err(InvalidArgumentError::new(
                            "Bootstrap legacy IDs must be globally unique, at most 20000 in total.",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Change Feed (`DtekDataApiClient.ChangeFeed.cs`)
    // ------------------------------------------------------------------------

    pub async fn get_telegram_changes(
        &self,
        after: Option<&DataApiChangeCursor>,
        cancel: CancellationToken,
    ) -> Result<DataApiChangePage, DataApiClientError> {
        let path = match after {
            Some(c) => format!(
                "{RUNTIME_PREFIX}telegram/changes?epoch={}&regional_after={}&address_after={}&wait_seconds=20",
                c.epoch, c.regional, c.address
            ),
            None => format!("{RUNTIME_PREFIX}telegram/changes"),
        };

        let request_timeout = if after.is_some() {
            self.timeout.max(Duration::from_secs(30))
        } else {
            self.timeout
        };
        let body = self
            .send_runtime_with_timeout(
                Method::GET,
                &path,
                None::<&()>,
                false,
                false,
                request_timeout,
                cancel,
            )
            .await?
            .body;

        let cursor = DataApiChangeCursor {
            epoch: required_positive_i64(&body, "epoch")?,
            regional: required_non_negative_i64(&body, "regional_cursor")?,
            address: required_non_negative_i64(&body, "address_cursor")?,
        };
        let reset = required_bool(&body, "reset")?;
        let baseline = after.is_none() || reset;
        if let Some(prev) = after {
            if !baseline
                && (cursor.epoch != prev.epoch
                    || cursor.regional < prev.regional
                    || cursor.address < prev.address)
            {
                return Err(DtekDataApiError::invalid_response().into());
            }
        }

        let regions = read_change_hints(
            &body,
            "regions",
            "source_id",
            "snapshot_id",
            after.map_or(0, |c| c.regional),
            cursor.regional,
            baseline,
        )?;
        let addresses = read_change_hints(
            &body,
            "addresses",
            "address_id",
            "cursor",
            after.map_or(0, |c| c.address),
            cursor.address,
            baseline,
        )?;

        Ok(DataApiChangePage {
            cursor,
            reset,
            regions,
            addresses,
        })
    }

    // ------------------------------------------------------------------------
    // Runtime (`DtekDataApiClient.Runtime.cs`)
    // ------------------------------------------------------------------------

    pub async fn get_bot_metadata(
        &self,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiBotMetadata, DataApiClientError> {
        let path = format!("{RUNTIME_PREFIX}telegram/bot");
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        let result: DtekDataApiBotMetadata = deserialize_runtime(&resp.body)?;
        let _ = required_str(&resp.body, "username")?;
        let Some(bot_id_node) = resp.body.get("bot_id") else {
            return Err(DtekDataApiError::invalid_response().into());
        };
        if !(bot_id_node.is_null() || bot_id_node.is_i64()) {
            return Err(DtekDataApiError::invalid_response().into());
        }
        if result
            .bot_id
            .is_some_and(|id| id <= 0 || id >= MAX_SAFE_TELEGRAM_ID)
            || !required_bool(&resp.body, "shared_subscriptions")?
        {
            return Err(DtekDataApiError::invalid_response().into());
        }
        Ok(result)
    }

    pub async fn get_region(
        &self,
        source_id: &str,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiRegionSchedule, DataApiClientError> {
        let is_oe = OE_OUTAGE_REGIONS
            .iter()
            .any(|region| region.source_id == source_id);
        if !is_oe {
            validate_dtek_source(source_id)?;
        }
        let path = format!(
            "{RUNTIME_PREFIX}sources/{}/schedule",
            encode_uri_component(source_id)
        );
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;

        if required_str(&resp.body, "source_id")? != source_id {
            return Err(DtekDataApiError::invalid_response().into());
        }
        let result: DtekDataApiRegionSchedule = deserialize_runtime(&resp.body)?;
        let _ = required_str(&resp.body, "region")?;
        let _ = required_str(&resp.body, "affiliation")?;
        let _ = required_str(&resp.body, "source_url")?;
        let _ = required_str(&resp.body, "observed_at")?;
        let _ = required_positive_i64(&resp.body, "snapshot_id")?;
        let _ = required_bool(&resp.body, "is_stale")?;
        let _ = required_object(&resp.body, "fact")?;
        let preset = required_object(&resp.body, "preset")?;
        validate_optional_timestamp(&resp.body, "last_checked_at")?;

        let origin = validate_optional_schedule_source(&resp.body, "schedule_source")?;
        let preset_origin = validate_optional_schedule_source(preset, "schedule_source")?;
        if let (Some(o), Some(po)) = (&origin, &preset_origin) {
            if (o.kind.as_str(), o.name.as_str(), o.url.as_deref())
                != (po.kind.as_str(), po.name.as_str(), po.url.as_deref())
            {
                return Err(DtekDataApiError::invalid_response().into());
            }
        }
        let Some(messages) = resp.body.get("messages") else {
            return Err(DtekDataApiError::invalid_response().into());
        };
        if !(messages.is_array() || messages.is_object()) {
            return Err(DtekDataApiError::invalid_response().into());
        }

        Ok(result)
    }

    /// Read a house for setup before any user subscription exists. The regular
    /// cache covers subscribed houses only on the subscriptions-only API profile.
    /// Neither request creates a subscription or a street watch.
    pub async fn get_setup_address_state(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
        cancel: CancellationToken,
    ) -> Result<Option<DtekDataApiSubscription>, DataApiClientError> {
        if let Some(row) = self
            .get_cached_address_state(source_id, settlement, street, building, cancel.clone())
            .await?
        {
            if has_confirmed_setup_lines(&row) {
                return Ok(Some(row));
            }
        }

        let query = build_query_string([
            ("source_id", source_id),
            ("settlement", settlement),
            ("street", street),
            ("building", building),
        ]);
        let path = format!("{RUNTIME_PREFIX}catalog/building-state?{query}");
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, true, cancel)
            .await?;
        let body = &resp.body;
        if resp.status == StatusCode::ACCEPTED {
            validate_pending(body, source_id, settlement, street, Some(building))?;
            return Ok(None);
        }

        let verify_address = |item: &Value| -> Result<(), DtekDataApiError> {
            if required_str(item, "source_id")? != source_id
                || required_str(item, "settlement")? != settlement
                || required_str(item, "street")? != street
                || required_str(item, "building")? != building
            {
                return Err(DtekDataApiError::invalid_response());
            }
            Ok(())
        };
        verify_address(body)?;
        let state = required_object(body, "state")?;
        verify_address(required_object(state, "address")?)?;

        // Live replies carry last_checked_at and may omit cache-only flags.
        // Use the supplied state verbatim, including all lines and their IDs.
        let row: DtekDataApiSubscription = deserialize_runtime(body)?;
        if row.id != 0 || row.user_subscription_id != 0 || row.address_id.is_some() {
            return Err(DtekDataApiError::invalid_response().into());
        }
        validate_address_metadata_fields(body, state, row.is_stale)?;
        if state.get("lines").is_some_and(|lines| !lines.is_array()) {
            return Err(DtekDataApiError::invalid_response().into());
        }
        Ok(has_confirmed_setup_lines(&row).then_some(row))
    }

    /// Reads public cached provider facts for setup only (never returns personal IDs).
    pub async fn get_cached_address_state(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
        cancel: CancellationToken,
    ) -> Result<Option<DtekDataApiSubscription>, DataApiClientError> {
        validate_address(source_id, settlement, street, building)?;
        let mut offset: i32 = 0;
        loop {
            let offset_str = offset.to_string();
            let query = build_query_string([
                ("source_id", source_id),
                ("settlement", settlement),
                ("street", street),
                ("limit", "100"),
                ("offset", offset_str.as_str()),
            ]);
            let path = format!("{RUNTIME_PREFIX}addresses?{query}");
            let resp = self
                .send_runtime(
                    Method::GET,
                    &path,
                    None::<&()>,
                    false,
                    false,
                    cancel.clone(),
                )
                .await?;
            let addresses = required_array(&resp.body, "addresses")?;
            let total = required_count(&resp.body, "total")?;
            let next = required_offset(&resp.body)?;
            validate_page_result(addresses.len(), total, next, 100, offset)?;

            for address in addresses {
                if (
                    required_str(address, "source_id")?,
                    required_str(address, "settlement")?,
                    required_str(address, "street")?,
                ) != (source_id, settlement, street)
                {
                    return Err(DtekDataApiError::invalid_response().into());
                }
                if required_str(address, "building")? != building {
                    continue;
                }
                let address_id = required_str(address, "address_id")?;
                if !is_valid_opaque_id(address_id) {
                    return Err(DtekDataApiError::invalid_response().into());
                }

                let state_path = format!(
                    "{RUNTIME_PREFIX}states/{}",
                    encode_uri_component(address_id)
                );
                let state_resp = self
                    .send_runtime(Method::GET, &state_path, None::<&()>, false, false, cancel)
                    .await?;
                let body = &state_resp.body;
                if (
                    required_str(body, "source_id")?,
                    required_str(body, "settlement")?,
                    required_str(body, "street")?,
                    required_str(body, "building")?,
                ) != (source_id, settlement, street, building)
                    || required_str(body, "address_id")? != address_id
                {
                    return Err(DtekDataApiError::invalid_response().into());
                }
                let Some(state) = body.get("state") else {
                    return Err(DtekDataApiError::invalid_response().into());
                };
                if !(state.is_object() || state.is_null()) {
                    return Err(DtekDataApiError::invalid_response().into());
                }
                validate_address_metadata(body, state)?;
                let metadata: DtekDataApiSubscription = deserialize_runtime(body)?;
                if state.is_null() && metadata.schedule_fallback.is_none() {
                    return Ok(None);
                }
                if state.is_object() {
                    let state_addr = required_object(state, "address")?;
                    if (
                        required_str(state_addr, "source_id")?,
                        required_str(state_addr, "settlement")?,
                        required_str(state_addr, "street")?,
                        required_str(state_addr, "building")?,
                    ) != (source_id, settlement, street, building)
                    {
                        return Err(DtekDataApiError::invalid_response().into());
                    }
                }
                let presence = required_object(body, "catalog_presence")?;
                let presence_status = required_str(presence, "status")?;
                if !matches!(presence_status, "present" | "missing" | "unknown") {
                    return Err(DtekDataApiError::invalid_response().into());
                }
                let last_checked_at = body
                    .get("last_checked_at")
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                return Ok(Some(DtekDataApiSubscription {
                    id: 0,
                    user_subscription_id: 0,
                    address_id: Some(address_id.to_owned()),
                    source_id: source_id.to_owned(),
                    settlement: settlement.to_owned(),
                    street: street.to_owned(),
                    building: building.to_owned(),
                    label: String::new(),
                    enabled: true,
                    monitoring_active: true,
                    is_stale: required_bool(body, "is_stale")?,
                    state: if state.is_object() {
                        Some(state.clone())
                    } else {
                        None
                    },
                    observed_at: None,
                    last_checked_at,
                    availability: metadata.availability,
                    data_status: metadata.data_status,
                    schedule_fallback: metadata.schedule_fallback,
                    catalog_presence: Some(DtekDataApiCatalogPresence {
                        status: presence_status.to_owned(),
                    }),
                    telegram_compat: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                }));
            }

            match next {
                None => return Ok(None),
                Some(next_off) => {
                    offset = next_off;
                    if offset > 100_000 {
                        return Err(DtekDataApiError::invalid_response().into());
                    }
                }
            }
        }
    }

    pub async fn ensure_street_watch(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        ttl_seconds: i32,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiStreetWatch, DataApiClientError> {
        validate_dtek_source(source_id)?;
        if settlement.trim().is_empty() && street.trim().is_empty() {
            return Err(InvalidArgumentError::new("An exact supplier street is required.").into());
        }
        if !(60..=3600).contains(&ttl_seconds) {
            return Err(InvalidArgumentError::new(
                "Street watch TTL must be between 60 and 3600 seconds.",
            )
            .into());
        }

        let payload = json!({
            "watches": [{ "source_id": source_id, "settlement": settlement, "street": street }],
            "replace": false,
            "ttl_seconds": ttl_seconds
        });
        let path = format!("{RUNTIME_PREFIX}watches");
        let resp = self
            .send_runtime(Method::POST, &path, Some(&payload), false, true, cancel)
            .await?;

        if !required_bool(&resp.body, "reads_use_cache")?
            || required_str(&resp.body, "collection")? != "background"
        {
            return Err(DtekDataApiError::invalid_response().into());
        }

        let watches = required_array(&resp.body, "watches")?;
        let mut matched: Option<&Value> = None;
        for item in watches {
            if required_str(item, "source_id")? == source_id
                && required_str(item, "settlement")? == settlement
                && required_str(item, "street")? == street
            {
                if matched.is_some() {
                    return Err(DtekDataApiError::invalid_response().into());
                }
                matched = Some(item);
            }
        }
        let Some(watch_val) = matched else {
            return Err(DtekDataApiError::invalid_response().into());
        };
        if required_str(watch_val, "id")?.trim().is_empty() {
            return Err(DtekDataApiError::invalid_response().into());
        }
        deserialize_runtime(watch_val).map_err(Into::into)
    }

    pub async fn delete_watch(
        &self,
        watch_id: &str,
        cancel: CancellationToken,
    ) -> Result<(), DataApiClientError> {
        if !is_valid_opaque_id(watch_id) {
            return Err(InvalidArgumentError::new("Invalid street watch identifier.").into());
        }
        let path = format!("{RUNTIME_PREFIX}watches/{}", encode_uri_component(watch_id));
        let resp = self
            .send_runtime(Method::DELETE, &path, None::<&()>, false, false, cancel)
            .await?;
        if !required_bool(&resp.body, "deleted")? {
            return Err(DtekDataApiError::invalid_response().into());
        }
        Ok(())
    }

    pub async fn upsert_user(
        &self,
        telegram_id: i64,
        profile: &DtekDataApiUserProfile,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiUser, DataApiClientError> {
        let path = user_path(telegram_id)?;
        let resp = self
            .send_runtime(Method::PUT, &path, Some(profile), false, false, cancel)
            .await?;
        read_user(required_object(&resp.body, "user")?, telegram_id).map_err(Into::into)
    }

    pub async fn get_user(
        &self,
        telegram_id: i64,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiUser, DataApiClientError> {
        let path = user_path(telegram_id)?;
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        read_user(required_object(&resp.body, "user")?, telegram_id).map_err(Into::into)
    }

    pub async fn get_subscriptions(
        &self,
        telegram_id: i64,
        limit: i32,
        offset: i32,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiSubscriptionsPage, DataApiClientError> {
        validate_page(limit, offset)?;
        let limit_s = limit.to_string();
        let offset_s = offset.to_string();
        let path = format!(
            "{}/subscriptions?{}",
            user_path(telegram_id)?,
            build_query_string([("limit", limit_s.as_str()), ("offset", offset_s.as_str())])
        );
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        let user = read_user(required_object(&resp.body, "user")?, telegram_id)?;
        let raw_subs = required_array(&resp.body, "subscriptions")?;
        let mut subscriptions = Vec::with_capacity(raw_subs.len());
        let mut seen_ids = HashSet::with_capacity(raw_subs.len());
        for item in raw_subs {
            let sub = read_subscription(item, None)?;
            if !seen_ids.insert(sub.id) {
                return Err(DtekDataApiError::invalid_response().into());
            }
            subscriptions.push(sub);
        }
        let total = required_count(&resp.body, "total")?;
        let next_offset = required_offset(&resp.body)?;
        validate_page_result(subscriptions.len(), total, next_offset, limit, offset)?;
        Ok(DtekDataApiSubscriptionsPage {
            user,
            subscriptions,
            total,
            next_offset,
        })
    }

    /// Reads address settings without depending on the availability or shape of schedule payloads.
    pub async fn get_subscription_summaries(
        &self,
        telegram_id: i64,
        limit: i32,
        offset: i32,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiSubscriptionsPage, DataApiClientError> {
        validate_page(limit, offset)?;
        let limit_s = limit.to_string();
        let offset_s = offset.to_string();
        let path = format!(
            "{}/subscriptions?{}",
            user_path(telegram_id)?,
            build_query_string([("limit", limit_s.as_str()), ("offset", offset_s.as_str())])
        );
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        let user = read_user(required_object(&resp.body, "user")?, telegram_id)?;
        let raw_subs = required_array(&resp.body, "subscriptions")?;
        let mut subscriptions = Vec::with_capacity(raw_subs.len());
        let mut seen_ids = HashSet::with_capacity(raw_subs.len());
        for item in raw_subs {
            let sub = read_subscription_summary(item)?;
            if !seen_ids.insert(sub.id) {
                return Err(DtekDataApiError::invalid_response().into());
            }
            subscriptions.push(sub);
        }
        let total = required_count(&resp.body, "total")?;
        let next_offset = required_offset(&resp.body)?;
        validate_page_result(subscriptions.len(), total, next_offset, limit, offset)?;
        Ok(DtekDataApiSubscriptionsPage {
            user,
            subscriptions,
            total,
            next_offset,
        })
    }

    pub async fn get_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiSubscription, DataApiClientError> {
        let path = subscription_path(telegram_id, subscription_id)?;
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        read_subscription(&resp.body, Some(subscription_id)).map_err(Into::into)
    }

    pub async fn add_subscription(
        &self,
        telegram_id: i64,
        subscription: &DtekDataApiSubscriptionCreate,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiSubscriptionCreateResult, DataApiClientError> {
        validate_address(
            &subscription.source_id,
            &subscription.settlement,
            &subscription.street,
            &subscription.building,
        )?;
        if subscription.label.chars().count() > 100 {
            return Err(
                InvalidArgumentError::new("Label must contain at most 100 characters.").into(),
            );
        }
        let path = format!("{}/subscriptions", user_path(telegram_id)?);
        let resp = self
            .send_runtime(Method::POST, &path, Some(subscription), true, true, cancel)
            .await?;

        if resp.status == StatusCode::ACCEPTED {
            validate_pending(
                &resp.body,
                &subscription.source_id,
                &subscription.settlement,
                &subscription.street,
                Some(&subscription.building),
            )?;
            return Ok(DtekDataApiSubscriptionCreateResult {
                pending: true,
                subscription: None,
            });
        }

        let created = read_subscription(&resp.body, None)?;
        if (
            created.source_id.as_str(),
            created.settlement.as_str(),
            created.street.as_str(),
            created.building.as_str(),
        ) != (
            subscription.source_id.as_str(),
            subscription.settlement.as_str(),
            subscription.street.as_str(),
            subscription.building.as_str(),
        ) {
            return Err(DtekDataApiError::invalid_response().into());
        }
        Ok(DtekDataApiSubscriptionCreateResult {
            pending: false,
            subscription: Some(created),
        })
    }

    pub async fn update_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        changes: &DtekDataApiSubscriptionUpdate,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiSubscription, DataApiClientError> {
        if (changes.label.is_none() && changes.enabled.is_none())
            || changes
                .label
                .as_deref()
                .is_some_and(|l| l.chars().count() > 100)
        {
            return Err(InvalidArgumentError::new(
                "Provide a label of at most 100 characters or an enabled state.",
            )
            .into());
        }
        let path = subscription_path(telegram_id, subscription_id)?;
        let resp = self
            .send_runtime(Method::PATCH, &path, Some(changes), false, false, cancel)
            .await?;
        read_subscription(&resp.body, Some(subscription_id)).map_err(Into::into)
    }

    pub async fn delete_subscription(
        &self,
        telegram_id: i64,
        subscription_id: i64,
        cancel: CancellationToken,
    ) -> Result<(), DataApiClientError> {
        let path = subscription_path(telegram_id, subscription_id)?;
        let resp = self
            .send_runtime(Method::DELETE, &path, None::<&()>, false, false, cancel)
            .await?;
        if !required_bool(&resp.body, "deleted")? {
            return Err(DtekDataApiError::invalid_response().into());
        }
        Ok(())
    }

    pub async fn get_settlements(
        &self,
        source_id: &str,
        query: &str,
        limit: i32,
        offset: i32,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiSettlementsPage, DataApiClientError> {
        validate_dtek_source(source_id)?;
        validate_page(limit, offset)?;
        let path = format!(
            "{RUNTIME_PREFIX}catalog/settlements?{}",
            catalog_query(source_id, query, limit, offset)
        );
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        validate_source_response(&resp.body, source_id)?;
        let result: DtekDataApiSettlementsPage = deserialize_runtime(&resp.body)?;
        let values = required_unique_string_array(&resp.body, "settlements")?;
        validate_page_result(
            values.len(),
            required_count(&resp.body, "total")?,
            required_offset(&resp.body)?,
            limit,
            offset,
        )?;
        let _ = required_bool(&resp.body, "required")?;
        let _ = required_positive_i64(&resp.body, "catalog_revision")?;
        Ok(result)
    }

    pub async fn get_streets(
        &self,
        source_id: &str,
        settlement: &str,
        query: &str,
        limit: i32,
        offset: i32,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiStreetsPage, DataApiClientError> {
        validate_dtek_source(source_id)?;
        validate_page(limit, offset)?;
        let path = format!(
            "{RUNTIME_PREFIX}catalog/streets?{}&{}",
            catalog_query(source_id, query, limit, offset),
            build_query_string([("settlement", settlement)])
        );
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, false, cancel)
            .await?;
        validate_source_response(&resp.body, source_id)?;
        if required_str(&resp.body, "settlement")? != settlement {
            return Err(DtekDataApiError::invalid_response().into());
        }
        let result: DtekDataApiStreetsPage = deserialize_runtime(&resp.body)?;
        let values = required_unique_string_array(&resp.body, "streets")?;
        validate_page_result(
            values.len(),
            required_count(&resp.body, "total")?,
            required_offset(&resp.body)?,
            limit,
            offset,
        )?;
        let _ = required_bool(&resp.body, "street_optional")?;
        let _ = required_positive_i64(&resp.body, "catalog_revision")?;
        Ok(result)
    }

    pub async fn get_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        query: &str,
        page: CatalogPage,
        cancel: CancellationToken,
    ) -> Result<DtekDataApiBuildingsPage, DataApiClientError> {
        let CatalogPage { limit, offset } = page;
        validate_dtek_source(source_id)?;
        validate_page(limit, offset)?;
        let path = format!(
            "{RUNTIME_PREFIX}catalog/buildings?{}&{}",
            catalog_query(source_id, query, limit, offset),
            build_query_string([("settlement", settlement), ("street", street)])
        );
        let resp = self
            .send_runtime(Method::GET, &path, None::<&()>, false, true, cancel)
            .await?;
        if resp.status == StatusCode::ACCEPTED {
            validate_pending(&resp.body, source_id, settlement, street, None)?;
            return Ok(DtekDataApiBuildingsPage {
                source_id: source_id.to_owned(),
                settlement: settlement.to_owned(),
                street: street.to_owned(),
                buildings: Vec::new(),
                unconfirmed_buildings: Vec::new(),
                total: 0,
                next_offset: None,
                reads_use_cache: true,
                pending: true,
            });
        }

        // Unlike settlements and streets, a successful building lookup can
        // come directly from the provider (reads_use_cache=false).
        let _ = required_bool(&resp.body, "reads_use_cache")?;
        if required_str(&resp.body, "source_id")? != source_id
            || required_str(&resp.body, "settlement")? != settlement
            || required_str(&resp.body, "street")? != street
        {
            return Err(DtekDataApiError::invalid_response().into());
        }
        let result: DtekDataApiBuildingsPage = deserialize_runtime(&resp.body)?;
        let values = required_unique_string_array(&resp.body, "buildings")?;
        validate_page_result(
            values.len(),
            required_count(&resp.body, "total")?,
            required_offset(&resp.body)?,
            limit,
            offset,
        )?;
        if resp.body.get("unconfirmed_buildings").is_some() {
            let unconfirmed = required_unique_string_array(&resp.body, "unconfirmed_buildings")?;
            let value_set: HashSet<&str> = values.iter().copied().collect();
            if unconfirmed.iter().any(|u| !value_set.contains(u)) {
                return Err(DtekDataApiError::invalid_response().into());
            }
        }
        Ok(result)
    }

    // ------------------------------------------------------------------------
    // Core HTTP Dispatch
    // ------------------------------------------------------------------------

    async fn send_migration_post<P, T>(
        &self,
        path: &str,
        payload: &P,
        import_conflict: bool,
        cancel: CancellationToken,
    ) -> Result<T, DataApiClientError>
    where
        P: Serialize + ?Sized,
        T: DeserializeOwned + 'static,
    {
        if cancel.is_cancelled() {
            return Err(DataApiClientError::Canceled);
        }
        self.throw_if_rate_limited()?;

        let url = self
            .base_url
            .join(path)
            .map_err(|_| DtekDataApiError::transport_error())?;
        let body_bytes =
            serde_json::to_vec(payload).map_err(|_| DtekDataApiError::transport_error())?;

        let deadline = tokio::time::Instant::now() + self.timeout;
        let req = self
            .http
            .post(url)
            .header(USER_AGENT, DATA_API_USER_AGENT)
            .header(AUTHORIZATION, format!("Bearer {}", self.service_token))
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes);

        let response = self.dispatch_request(req, &cancel, deadline).await?;
        let status = response.status();
        let retry_after = parse_retry_after_headers(response.headers(), self.clock.now_utc());
        self.remember_rate_limit(status, retry_after);

        let conflict = import_conflict && status == StatusCode::CONFLICT;
        if status != StatusCode::OK && !conflict {
            return Err(DtekDataApiError::with_status(
                classify_status(status),
                Some(status),
                retry_after,
            )
            .into());
        }

        let bytes = self
            .read_bounded_response(response, status, &cancel, deadline)
            .await?;

        let Some(parsed_doc) = parse_json_bounded(&bytes, JSON_MAX_DEPTH) else {
            return Err(DtekDataApiError::with_status(
                "invalid_response",
                Some(status),
                retry_after,
            )
            .into());
        };

        let root = if conflict {
            match parsed_doc.get("detail").filter(|v| v.is_object()) {
                Some(detail) => detail,
                None => {
                    return Err(DtekDataApiError::with_status(
                        "invalid_response",
                        Some(status),
                        retry_after,
                    )
                    .into());
                }
            }
        } else {
            &parsed_doc
        };

        if !root.is_object()
            || root.get("telegram_id").and_then(Value::as_i64).is_none()
            || root.get("user_id").is_none()
        {
            return Err(DtekDataApiError::with_status(
                "invalid_response",
                Some(status),
                retry_after,
            )
            .into());
        }

        let is_import =
            std::any::TypeId::of::<T>() == std::any::TypeId::of::<DtekDataApiImportResult>();
        validate_migration_response_fields(root, is_import).map_err(|_| {
            DtekDataApiError::with_status("invalid_response", Some(status), retry_after)
        })?;

        if conflict && root.get("can_apply").and_then(Value::as_bool) == Some(true) {
            return Err(DtekDataApiError::with_status(
                "invalid_response",
                Some(status),
                retry_after,
            )
            .into());
        }

        serde_json::from_value::<T>(root.clone()).map_err(|_| {
            DtekDataApiError::with_status("invalid_response", Some(status), retry_after).into()
        })
    }

    async fn send_runtime<P>(
        &self,
        method: Method,
        path: &str,
        payload: Option<&P>,
        allow_created: bool,
        allow_pending: bool,
        cancel: CancellationToken,
    ) -> Result<RuntimeResponse, DataApiClientError>
    where
        P: Serialize + ?Sized,
    {
        self.send_runtime_with_timeout(
            method,
            path,
            payload,
            allow_created,
            allow_pending,
            self.timeout,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_runtime_with_timeout<P>(
        &self,
        method: Method,
        path: &str,
        payload: Option<&P>,
        allow_created: bool,
        allow_pending: bool,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<RuntimeResponse, DataApiClientError>
    where
        P: Serialize + ?Sized,
    {
        if cancel.is_cancelled() {
            return Err(DataApiClientError::Canceled);
        }
        self.throw_if_rate_limited()?;

        let url = self
            .base_url
            .join(path)
            .map_err(|_| DtekDataApiError::transport_error())?;

        let deadline = tokio::time::Instant::now() + timeout;
        let mut req = self
            .http
            .request(method, url)
            .header(USER_AGENT, DATA_API_USER_AGENT)
            .header(AUTHORIZATION, format!("Bearer {}", self.service_token))
            .header(ACCEPT, "application/json");

        if self.track_change_interests.load(Ordering::Relaxed)
            && path.starts_with("api/integrations/v1/telegram/users/")
        {
            req = req.header("X-Telegram-Change-Interests", "1");
        }

        if let Some(p) = payload {
            let body_bytes =
                serde_json::to_vec(p).map_err(|_| DtekDataApiError::transport_error())?;
            req = req
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes);
        }

        let response = self.dispatch_request(req, &cancel, deadline).await?;
        let status = response.status();
        let retry_after = parse_retry_after_headers(response.headers(), self.clock.now_utc());
        self.remember_rate_limit(status, retry_after);

        let success = status == StatusCode::OK
            || (allow_created && status == StatusCode::CREATED)
            || (allow_pending && status == StatusCode::ACCEPTED);

        let bytes = self
            .read_bounded_response(response, status, &cancel, deadline)
            .await?;

        let Some(body) = parse_json_bounded(&bytes, JSON_MAX_DEPTH) else {
            let classification = if success {
                "invalid_response"
            } else {
                classify_status(status)
            };
            return Err(
                DtekDataApiError::with_status(classification, Some(status), retry_after).into(),
            );
        };

        if !success {
            let mut classification = classify_status(status).to_owned();
            if let Some(code) = body
                .as_object()
                .and_then(|o| o.get("detail"))
                .and_then(Value::as_object)
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
            {
                if RUNTIME_ERROR_CODES.contains(&code) {
                    classification = code.to_owned();
                }
            }
            return Err(
                DtekDataApiError::with_status(classification, Some(status), retry_after).into(),
            );
        }

        if !body.is_object() {
            return Err(DtekDataApiError::invalid_response().into());
        }

        Ok(RuntimeResponse { status, body })
    }

    async fn dispatch_request(
        &self,
        req: reqwest::RequestBuilder,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, DataApiClientError> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(DataApiClientError::Canceled),
            _ = tokio::time::sleep_until(deadline) => Err(DtekDataApiError::timeout().into()),
            res = req.send() => match res {
                Ok(resp) => Ok(resp),
                Err(err) => {
                    if cancel.is_cancelled() {
                        Err(DataApiClientError::Canceled)
                    } else if err.is_timeout() {
                        Err(DtekDataApiError::timeout().into())
                    } else {
                        Err(DtekDataApiError::transport_error().into())
                    }
                }
            }
        }
    }

    async fn read_bounded_response(
        &self,
        response: reqwest::Response,
        status: StatusCode,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<u8>, DataApiClientError> {
        match read_bounded_body(response, self.max_response_bytes, cancel, Some(deadline)).await {
            Ok(bytes) => Ok(bytes),
            Err(BoundedReadError::TooLarge) => {
                Err(DtekDataApiError::with_status("response_too_large", Some(status), None).into())
            }
            Err(BoundedReadError::Canceled) => Err(DataApiClientError::Canceled),
            Err(BoundedReadError::Timeout) => Err(DtekDataApiError::timeout().into()),
            Err(BoundedReadError::Transport) => Err(DtekDataApiError::transport_error().into()),
        }
    }

    fn throw_if_rate_limited(&self) -> Result<(), DataApiClientError> {
        let now = self.clock.now_utc();
        let until = *self.rate_limited_until.lock();
        if let Some(target) = until {
            if target > now {
                let remaining = (target - now).to_std().unwrap_or(Duration::from_secs(1));
                return Err(DtekDataApiError::with_status(
                    "rate_limited",
                    Some(StatusCode::TOO_MANY_REQUESTS),
                    Some(remaining),
                )
                .into());
            }
        }
        Ok(())
    }

    fn remember_rate_limit(&self, status: StatusCode, retry_after: Option<Duration>) {
        if status != StatusCode::TOO_MANY_REQUESTS {
            return;
        }
        let mut delay = retry_after.unwrap_or(Duration::from_secs(30));
        if delay < Duration::from_secs(1) {
            delay = Duration::from_secs(1);
        }
        let now = self.clock.now_utc();
        let until = chrono::Duration::from_std(delay)
            .ok()
            .and_then(|d| now.checked_add_signed(d))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);

        let mut guard = self.rate_limited_until.lock();
        if guard.is_none_or(|prev| until > prev) {
            *guard = Some(until);
        }
    }
}

// ----------------------------------------------------------------------------
// Validation Helpers
// ----------------------------------------------------------------------------

fn validate_base_url(
    base_url: &str,
    allow_http_for_test: bool,
) -> Result<Url, InvalidArgumentError> {
    if base_url.chars().any(char::is_whitespace)
        || base_url.contains('\\')
        || base_url.contains('?')
        || base_url.contains('#')
    {
        return Err(InvalidArgumentError::new(
            "Base URL must be an absolute HTTPS URL without credentials, query, or fragment.",
        ));
    }
    let parsed = Url::parse(base_url).map_err(|_| {
        InvalidArgumentError::new(
            "Base URL must be an absolute HTTPS URL without credentials, query, or fragment.",
        )
    })?;
    let scheme_ok =
        parsed.scheme() == "https" || (allow_http_for_test && parsed.scheme() == "http");
    if !scheme_ok
        || parsed.host_str().is_none_or(|h| h.trim().is_empty())
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(InvalidArgumentError::new(
            "Base URL must be an absolute HTTPS URL without credentials, query, or fragment.",
        ));
    }
    let trimmed = format!("{}/", parsed.as_str().trim_end_matches('/'));
    Url::parse(&trimmed).map_err(|_| {
        InvalidArgumentError::new(
            "Base URL must be an absolute HTTPS URL without credentials, query, or fragment.",
        )
    })
}

pub(crate) fn is_valid_service_token(token: &str) -> bool {
    SERVICE_TOKEN_RE
        .as_ref()
        .is_some_and(|re| re.is_match(token))
}

fn validate_telegram_id(telegram_id: i64) -> Result<(), InvalidArgumentError> {
    if telegram_id <= 0 || telegram_id >= MAX_SAFE_TELEGRAM_ID {
        return Err(InvalidArgumentError::new(
            "Telegram ID must be positive and below 2^52.",
        ));
    }
    Ok(())
}

fn validate_dtek_source(source_id: &str) -> Result<(), InvalidArgumentError> {
    if !DTEK_SOURCE_IDS.contains(&source_id) {
        return Err(InvalidArgumentError::new(
            "Source is not supported by the central DTEK adapter.",
        ));
    }
    Ok(())
}

fn validate_address(
    source_id: &str,
    settlement: &str,
    street: &str,
    building: &str,
) -> Result<(), InvalidArgumentError> {
    validate_dtek_source(source_id)?;
    if building.trim().is_empty() || (settlement.trim().is_empty() && street.trim().is_empty()) {
        return Err(InvalidArgumentError::new(
            "An exact supplier address is required.",
        ));
    }
    Ok(())
}

fn validate_page(limit: i32, offset: i32) -> Result<(), InvalidArgumentError> {
    if !(1..=100).contains(&limit) {
        return Err(InvalidArgumentError::new(
            "Page limit must be between 1 and 100.",
        ));
    }
    if offset < 0 {
        return Err(InvalidArgumentError::new(
            "Page offset must be non-negative.",
        ));
    }
    Ok(())
}

fn validate_page_result(
    count: usize,
    total: i32,
    next: Option<i32>,
    limit: i32,
    offset: i32,
) -> Result<(), DtekDataApiError> {
    let count_i32 = i32::try_from(count).map_err(|_| DtekDataApiError::invalid_response())?;
    if count_i32 > limit
        || total < count_i32
        || next.is_some_and(|n| n <= offset || n > total || count == 0)
    {
        return Err(DtekDataApiError::invalid_response());
    }
    Ok(())
}

fn user_path(telegram_id: i64) -> Result<String, InvalidArgumentError> {
    validate_telegram_id(telegram_id)?;
    Ok(format!("{RUNTIME_PREFIX}telegram/users/{telegram_id}"))
}

fn subscription_path(
    telegram_id: i64,
    subscription_id: i64,
) -> Result<String, InvalidArgumentError> {
    if subscription_id <= 0 {
        return Err(InvalidArgumentError::new(
            "Subscription ID must be positive.",
        ));
    }
    Ok(format!(
        "{}/subscriptions/{subscription_id}",
        user_path(telegram_id)?
    ))
}

fn catalog_query(source_id: &str, query: &str, limit: i32, offset: i32) -> String {
    let limit_s = limit.to_string();
    let offset_s = offset.to_string();
    build_query_string([
        ("source_id", source_id),
        ("q", query),
        ("limit", limit_s.as_str()),
        ("offset", offset_s.as_str()),
    ])
}

fn classify_status(status: StatusCode) -> &'static str {
    match status.as_u16() {
        300..=399 => "redirect_rejected",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        409 => "conflict",
        429 => "rate_limited",
        500..=599 => "server_error",
        _ => "unexpected_status",
    }
}

fn validate_import_request(request: &DtekDataApiImportRequest) -> Result<(), InvalidArgumentError> {
    if request.addresses.len() > MAXIMUM_IMPORT_ADDRESSES {
        return Err(InvalidArgumentError::new(
            "Import must contain at most 1000 unique addresses.",
        ));
    }
    let mut addresses = HashSet::with_capacity(request.addresses.len());
    let mut external_ids = HashSet::new();
    for address in &request.addresses {
        if address.source_id.trim().is_empty()
            || address.building.trim().is_empty()
            || address.external_ids.is_empty()
            || !addresses.insert((
                address.source_id.as_str(),
                address.settlement.as_str(),
                address.street.as_str(),
                address.building.as_str(),
            ))
        {
            return Err(InvalidArgumentError::new(
                "Import contains an invalid or duplicate address.",
            ));
        }
        for id in &address.external_ids {
            if id.trim().is_empty()
                || !external_ids.insert(id.as_str())
                || external_ids.len() > MAXIMUM_IMPORT_EXTERNAL_IDS
            {
                return Err(InvalidArgumentError::new(
                    "Import requires unique nonempty external IDs, at most 5000 in total.",
                ));
            }
        }
    }
    Ok(())
}

fn validate_migration_response_fields(
    root: &Value,
    is_import: bool,
) -> Result<(), DtekDataApiError> {
    let bool_fields: &[&str] = if is_import {
        &["dry_run", "can_apply"]
    } else {
        &["blocked"]
    };
    let count_fields: &[&str] = if is_import {
        &[
            "address_limit",
            "existing_address_count",
            "resulting_address_count",
        ]
    } else {
        &["paused_subscriptions"]
    };

    for field in bool_fields {
        let _ = required_bool(root, field)?;
    }
    for field in count_fields {
        if root
            .get(*field)
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .is_none()
        {
            return Err(DtekDataApiError::invalid_response());
        }
    }

    if is_import {
        let _ = required_array(root, "issues")?;
        let subscriptions = required_array(root, "subscriptions")?;
        for sub in subscriptions {
            let _ = required_array(sub, "external_ids")?;
            let _ = required_bool(sub, "enabled")?;
            if sub.get("user_subscription_id").is_none() || sub.get("address_id").is_none() {
                return Err(DtekDataApiError::invalid_response());
            }
            let presence = required_object(sub, "catalog_presence")?;
            let _ = required_str(presence, "status")?;
            for field in [
                "source_id",
                "settlement",
                "street",
                "building",
                "label",
                "action",
            ] {
                let _ = required_str(sub, field)?;
            }
        }
    } else if root.get("blocked_at").is_none() {
        return Err(DtekDataApiError::invalid_response());
    }

    Ok(())
}

fn validate_import_result(
    request: &DtekDataApiImportRequest,
    result: &DtekDataApiImportResult,
) -> Result<(), DtekDataApiError> {
    let requested: HashMap<(&str, &str, &str, &str), &Vec<String>> = request
        .addresses
        .iter()
        .map(|a| {
            (
                (
                    a.source_id.as_str(),
                    a.settlement.as_str(),
                    a.street.as_str(),
                    a.building.as_str(),
                ),
                &a.external_ids,
            )
        })
        .collect();

    let mut seen = HashSet::with_capacity(result.subscriptions.len());
    for item in &result.subscriptions {
        if item.user_subscription_id.is_some_and(|id| id <= 0)
            || !matches!(item.action.as_str(), "create" | "link" | "existing")
            || !matches!(
                item.catalog_presence.as_ref().map(|p| p.status.as_str()),
                Some("present" | "missing" | "unknown")
            )
        {
            return Err(DtekDataApiError::invalid_response());
        }
        let key = (
            item.source_id.as_str(),
            item.settlement.as_str(),
            item.street.as_str(),
            item.building.as_str(),
        );
        let Some(orig_external_ids) = requested.get(&key) else {
            return Err(DtekDataApiError::invalid_response());
        };
        if !seen.insert(key) || item.external_ids.len() != orig_external_ids.len() {
            return Err(DtekDataApiError::invalid_response());
        }
        let item_set: HashSet<&str> = item.external_ids.iter().map(String::as_str).collect();
        let orig_set: HashSet<&str> = orig_external_ids.iter().map(String::as_str).collect();
        if item_set != orig_set {
            return Err(DtekDataApiError::invalid_response());
        }
        if !request.dry_run && result.can_apply && item.user_subscription_id.is_none() {
            return Err(DtekDataApiError::invalid_response());
        }
    }

    if seen.len() != requested.len()
        || result.can_apply != result.issues.is_empty()
        || (!request.dry_run
            && result.can_apply
            && !request.addresses.is_empty()
            && result.user_id.is_none())
    {
        return Err(DtekDataApiError::invalid_response());
    }
    Ok(())
}

fn read_bootstrap_status(body: &Value) -> Result<DtekDataApiBootstrapStatus, DtekDataApiError> {
    let completed = required_bool(body, "completed")?;
    let Some(bot) = body.get("bot_id") else {
        return Err(DtekDataApiError::invalid_response());
    };
    let Some(bootstrap) = body.get("bootstrap_id") else {
        return Err(DtekDataApiError::invalid_response());
    };
    let Some(payload) = body.get("result") else {
        return Err(DtekDataApiError::invalid_response());
    };

    if !completed {
        if !(bot.is_null() && bootstrap.is_null() && payload.is_null()) {
            return Err(DtekDataApiError::invalid_response());
        }
        return Ok(DtekDataApiBootstrapStatus::default());
    }

    let status: DtekDataApiBootstrapStatus = deserialize_runtime(body)?;
    if status
        .bot_id
        .is_none_or(|id| id <= 0 || id >= MAX_SAFE_TELEGRAM_ID)
        || status
            .bootstrap_id
            .as_deref()
            .and_then(parse_strict_uuid_d)
            .is_none()
        || !payload.is_object()
    {
        return Err(DtekDataApiError::invalid_response());
    }
    let Some(result) = status.result.as_ref() else {
        return Err(DtekDataApiError::invalid_response());
    };

    let owners = required_array(payload, "owners")?;
    for field in [
        "owners_count",
        "personal_addresses_count",
        "legacy_bindings_count",
        "limits_increased_count",
    ] {
        let _ = required_count(payload, field)?;
    }
    for owner in owners {
        validate_migration_response_fields(owner, true)?;
        let _ = required_positive_i64(owner, "telegram_id")?;
        let Some(user) = owner.get("user_id") else {
            return Err(DtekDataApiError::invalid_response());
        };
        if !(user.is_i64() || user.is_null()) {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    validate_bootstrap_counts(result)?;
    Ok(status)
}

fn validate_bootstrap_counts(result: &DtekDataApiBootstrapResult) -> Result<(), DtekDataApiError> {
    if result.owners.len() > MAXIMUM_BOOTSTRAP_OWNERS {
        return Err(DtekDataApiError::invalid_response());
    }
    let owners_count =
        i32::try_from(result.owners.len()).map_err(|_| DtekDataApiError::invalid_response())?;
    let personal_count: usize = result.owners.iter().map(|o| o.subscriptions.len()).sum();
    let legacy_count: usize = result
        .owners
        .iter()
        .flat_map(|o| o.subscriptions.iter())
        .map(|s| s.external_ids.len())
        .sum();
    let personal_i32 =
        i32::try_from(personal_count).map_err(|_| DtekDataApiError::invalid_response())?;
    let legacy_i32 =
        i32::try_from(legacy_count).map_err(|_| DtekDataApiError::invalid_response())?;

    if result.owners_count != owners_count
        || result.personal_addresses_count != personal_i32
        || result.legacy_bindings_count != legacy_i32
        || personal_count > MAXIMUM_BOOTSTRAP_ADDRESSES
        || legacy_count > MAXIMUM_BOOTSTRAP_BINDINGS
        || result.limits_increased_count < 0
        || result.limits_increased_count > result.owners_count
    {
        return Err(DtekDataApiError::invalid_response());
    }

    let mut owner_ids = HashSet::with_capacity(result.owners.len());
    let mut personal_ids = HashSet::with_capacity(personal_count);

    for owner in &result.owners {
        if owner.telegram_id <= 0
            || owner.telegram_id >= MAX_SAFE_TELEGRAM_ID
            || owner.dry_run
            || !owner.can_apply
            || !owner.issues.is_empty()
            || owner.user_id.is_some_and(|id| id <= 0)
            || (!owner.subscriptions.is_empty() && owner.user_id.is_none())
            || owner.existing_address_count < 0
            || owner.resulting_address_count < owner.existing_address_count
            || owner.address_limit < owner.resulting_address_count
            || !owner_ids.insert(owner.telegram_id)
        {
            return Err(DtekDataApiError::invalid_response());
        }
        for row in &owner.subscriptions {
            let Some(sub_id) = row.user_subscription_id else {
                return Err(DtekDataApiError::invalid_response());
            };
            if sub_id <= 0 || !personal_ids.insert(sub_id) {
                return Err(DtekDataApiError::invalid_response());
            }
        }
    }

    Ok(())
}

fn read_change_hints(
    body: &Value,
    array_name: &str,
    target_field: &str,
    version_field: &str,
    mut after: i64,
    high_water: i64,
    baseline: bool,
) -> Result<Vec<DataApiChangeHint>, DtekDataApiError> {
    let items = required_array(body, array_name)?;
    if items.len() > 1000 || (baseline && !items.is_empty()) {
        return Err(DtekDataApiError::invalid_response());
    }
    let mut hints = Vec::with_capacity(items.len());
    for item in items {
        let target = required_str(item, target_field)?;
        let version = required_positive_i64(item, version_field)?;
        if !is_valid_opaque_id(target) || version <= after || version > high_water {
            return Err(DtekDataApiError::invalid_response());
        }
        let observed_at = item
            .get("committed_at")
            .and_then(Value::as_str)
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|dt| dt.with_timezone(&Utc));
        hints.push(DataApiChangeHint {
            target: target.to_owned(),
            version,
            observed_at,
        });
        after = version;
    }
    Ok(hints)
}

fn read_user(element: &Value, telegram_id: i64) -> Result<DtekDataApiUser, DtekDataApiError> {
    let user: DtekDataApiUser = deserialize_runtime(element)?;
    if required_positive_i64(element, "id")? != user.id
        || required_positive_i64(element, "telegram_id")? != telegram_id
        || required_count(element, "address_limit")? > 1000
    {
        return Err(DtekDataApiError::invalid_response());
    }
    let _ = required_count(element, "address_count")?;
    let _ = required_bool(element, "enabled")?;
    for field in ["first_name", "last_name", "username", "language_code"] {
        let _ = required_str(element, field)?;
    }
    let Some(blocked) = element.get("telegram_blocked_at") else {
        return Err(DtekDataApiError::invalid_response());
    };
    if !(blocked.is_null() || blocked.is_string()) {
        return Err(DtekDataApiError::invalid_response());
    }
    Ok(user)
}

fn read_subscription(
    element: &Value,
    expected_id: Option<i64>,
) -> Result<DtekDataApiSubscription, DtekDataApiError> {
    let result: DtekDataApiSubscription = deserialize_runtime(element)?;
    let id = required_positive_i64(element, "id")?;
    if required_positive_i64(element, "user_subscription_id")? != id
        || expected_id.is_some_and(|exp| id != exp)
    {
        return Err(DtekDataApiError::invalid_response());
    }
    for field in [
        "source_id",
        "settlement",
        "street",
        "building",
        "label",
        "created_at",
        "updated_at",
    ] {
        let _ = required_str(element, field)?;
    }
    if !DTEK_SOURCE_IDS.contains(&result.source_id.as_str()) || result.building.trim().is_empty() {
        return Err(DtekDataApiError::invalid_response());
    }
    let _ = required_bool(element, "enabled")?;
    let _ = required_bool(element, "monitoring_active")?;
    let _ = required_bool(element, "is_stale")?;
    for field in ["address_id", "observed_at", "last_checked_at"] {
        let Some(val) = element.get(field) else {
            return Err(DtekDataApiError::invalid_response());
        };
        if !(val.is_null() || val.is_string()) {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    let Some(state) = element.get("state") else {
        return Err(DtekDataApiError::invalid_response());
    };
    if !(state.is_null() || state.is_object()) {
        return Err(DtekDataApiError::invalid_response());
    }
    validate_address_metadata(element, state)?;
    let presence = required_object(element, "catalog_presence")?;
    if !matches!(
        required_str(presence, "status")?,
        "present" | "missing" | "unknown"
    ) {
        return Err(DtekDataApiError::invalid_response());
    }
    if state.is_object() {
        let addr = required_object(state, "address")?;
        if (
            required_str(addr, "source_id")?,
            required_str(addr, "settlement")?,
            required_str(addr, "street")?,
            required_str(addr, "building")?,
        ) != (
            result.source_id.as_str(),
            result.settlement.as_str(),
            result.street.as_str(),
            result.building.as_str(),
        ) {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    if let Some(compat) = element.get("telegram_compat") {
        if !compat.is_null() {
            if !compat.is_object() || required_count(compat, "version")? != 1 {
                return Err(DtekDataApiError::invalid_response());
            }
            let Some(outage_type) = compat.get("outage_type") else {
                return Err(DtekDataApiError::invalid_response());
            };
            if !(outage_type.is_null() || outage_type.is_string()) {
                return Err(DtekDataApiError::invalid_response());
            }
            let _ = required_bool(compat, "verified")?;
        }
    }
    Ok(result)
}

fn read_subscription_summary(element: &Value) -> Result<DtekDataApiSubscription, DtekDataApiError> {
    let id = required_positive_i64(element, "id")?;
    if required_positive_i64(element, "user_subscription_id")? != id {
        return Err(DtekDataApiError::invalid_response());
    }
    let source = required_str(element, "source_id")?;
    let settlement = required_str(element, "settlement")?;
    let street = required_str(element, "street")?;
    let building = required_str(element, "building")?;
    let label = required_str(element, "label")?;
    if !DTEK_SOURCE_IDS.contains(&source)
        || building.trim().is_empty()
        || (settlement.trim().is_empty() && street.trim().is_empty())
        || label.chars().count() > 100
    {
        return Err(DtekDataApiError::invalid_response());
    }
    Ok(DtekDataApiSubscription {
        id,
        user_subscription_id: id,
        source_id: source.to_owned(),
        settlement: settlement.to_owned(),
        street: street.to_owned(),
        building: building.to_owned(),
        label: label.to_owned(),
        enabled: required_bool(element, "enabled")?,
        monitoring_active: required_bool(element, "monitoring_active")?,
        ..DtekDataApiSubscription::default()
    })
}

fn has_confirmed_setup_lines(row: &DtekDataApiSubscription) -> bool {
    if row.is_stale
        || row
            .availability
            .as_deref()
            .is_some_and(|s| s != "available")
        || row
            .data_status
            .as_ref()
            .is_some_and(|s| s.status != "current")
        || row
            .catalog_presence
            .as_ref()
            .is_some_and(|p| p.status == "missing")
    {
        return false;
    }
    let Some(state) = row.state.as_ref() else {
        return false;
    };
    // A confirmed group may precede today's hourly publication.
    let published_later = state
        .pointer("/schedule_status/reason")
        .is_some_and(|reason| reason == "schedule_not_published");
    if state.get("address_available").is_some_and(|v| v != true)
        || state.get("context_only").is_some_and(|v| v != false)
        || state.get("schedule_applicable").is_some_and(|v| v != true)
        || state
            .pointer("/schedule_status/availability")
            .is_some_and(|s| s != "available" && !(s == "unavailable" && published_later))
    {
        return false;
    }
    state
        .get("lines")
        .and_then(Value::as_array)
        .is_some_and(|lines| {
            !lines.is_empty()
                && lines.iter().all(|line| {
                    line.pointer("/schedule/context_only") != Some(&Value::Bool(true))
                        && line
                            .get("group")
                            .and_then(Value::as_str)
                            .is_some_and(|group| {
                                GPV_GROUP_RE.as_ref().is_some_and(|re| re.is_match(group))
                            })
                })
        })
}

fn validate_address_metadata(body: &Value, state: &Value) -> Result<(), DtekDataApiError> {
    validate_address_metadata_fields(body, state, required_bool(body, "is_stale")?)
}

fn validate_address_metadata_fields(
    body: &Value,
    state: &Value,
    stale: bool,
) -> Result<(), DtekDataApiError> {
    validate_optional_timestamp(body, "last_checked_at")?;
    validate_optional_timestamp(body, "observed_at")?;

    if let Some(avail) = body.get("availability") {
        if !avail.is_null() {
            let value = required_str(body, "availability")?;
            if !matches!(
                value,
                "available"
                    | "pending"
                    | "stale"
                    | "waiting"
                    | "missing"
                    | "invalid"
                    | "unavailable"
            ) {
                return Err(DtekDataApiError::invalid_response());
            }
            if (value == "pending" && !state.is_null()) || (value == "available" && state.is_null())
            {
                return Err(DtekDataApiError::invalid_response());
            }
        }
    }

    if let Some(status) = body.get("data_status") {
        if !status.is_null() {
            if !status.is_object() {
                return Err(DtekDataApiError::invalid_response());
            }
            let value = required_str(status, "status")?;
            let _ = required_str(status, "message")?;
            if !matches!(value, "current" | "retained" | "pending")
                || (value == "current" && (stale || !state.is_object()))
                || (value == "retained" && (!stale || !state.is_object()))
                || (value == "pending" && (!stale || !state.is_null()))
            {
                return Err(DtekDataApiError::invalid_response());
            }
        }
    }

    if state.is_object() {
        let _ = validate_optional_schedule_source(state, "schedule_source")?;
        if let Some(schedule_status) = state.get("schedule_status") {
            if !schedule_status.is_object() {
                return Err(DtekDataApiError::invalid_response());
            }
            if !matches!(
                required_str(schedule_status, "availability")?,
                "available" | "context_only" | "unavailable" | "unknown"
            ) {
                return Err(DtekDataApiError::invalid_response());
            }
            let _ = required_str(schedule_status, "message")?;
            let _ = optional_str(schedule_status, "reason")?;
        }
        if let Some(lines) = state.get("lines").and_then(Value::as_array) {
            for line in lines {
                if let Some(schedule) = line.as_object().and_then(|o| o.get("schedule")) {
                    if !schedule.is_object() {
                        return Err(DtekDataApiError::invalid_response());
                    }
                    if schedule.get("context_only").is_some() {
                        let _ = required_bool(schedule, "context_only")?;
                    }
                }
            }
        }
    }

    if let Some(fallback) = body.get("schedule_fallback") {
        if !fallback.is_null() {
            validate_schedule_fallback(fallback, state)?;
        }
    }
    Ok(())
}

fn validate_optional_schedule_source(
    parent: &Value,
    field: &str,
) -> Result<Option<DtekDataApiScheduleSource>, DtekDataApiError> {
    let Some(source) = parent.get(field) else {
        return Ok(None);
    };
    if source.is_null() {
        return Ok(None);
    }
    if !source.is_object() {
        return Err(DtekDataApiError::invalid_response());
    }
    let kind = required_str(source, "kind")?;
    let name = required_str(source, "name")?;
    if !matches!(kind, "primary" | "fallback") || name.trim().is_empty() {
        return Err(DtekDataApiError::invalid_response());
    }
    let url = optional_str(source, "url")?;
    if kind == "fallback" && url.is_none_or(|u| u.trim().is_empty()) {
        return Err(DtekDataApiError::invalid_response());
    }
    if let Some(u) = url {
        let Ok(parsed) = Url::parse(u) else {
            return Err(DtekDataApiError::invalid_response());
        };
        if parsed.scheme() != "https"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    validate_optional_timestamp(source, "updated_at")?;
    validate_optional_timestamp(source, "checked_at")?;
    if let Some(confirmed) = source.get("confirmed") {
        if !(confirmed.is_null() || confirmed.is_boolean()) {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    deserialize_runtime(source).map(Some)
}

fn validate_schedule_fallback(fallback: &Value, state: &Value) -> Result<(), DtekDataApiError> {
    if !fallback.is_object() {
        return Err(DtekDataApiError::invalid_response());
    }
    let status = required_str(fallback, "status")?;
    if !matches!(status, "available" | "schedule_pending")
        || required_bool(fallback, "group_confirmed")?
    {
        return Err(DtekDataApiError::invalid_response());
    }
    let groups = required_unique_string_array(fallback, "groups")?;
    let Some(&group) = groups.first() else {
        return Err(DtekDataApiError::invalid_response());
    };
    if groups.len() != 1 || !GPV_GROUP_RE.as_ref().is_some_and(|re| re.is_match(group)) {
        return Err(DtekDataApiError::invalid_response());
    }

    let group_source = validate_optional_schedule_source(fallback, "group_source")?;
    let Some(gs) = group_source else {
        return Err(DtekDataApiError::invalid_response());
    };
    if gs.kind != "fallback"
        || gs.confirmed != Some(false)
        || gs.checked_at.is_none()
        || gs.url.as_deref().is_none_or(|u| u.trim().is_empty())
    {
        return Err(DtekDataApiError::invalid_response());
    }

    let schedule_source = validate_optional_schedule_source(fallback, "schedule_source")?;
    let display = required_bool(fallback, "display_schedule")?;
    let _ = required_str(fallback, "message")?;
    let lines = required_array(fallback, "lines")?;

    if (status == "schedule_pending" && (display || !lines.is_empty() || schedule_source.is_some()))
        || (status == "available" && (lines.len() != 1 || schedule_source.is_none()))
    {
        return Err(DtekDataApiError::invalid_response());
    }
    if display
        && state.is_object()
        && state.get("schedule_applicable").and_then(Value::as_bool) == Some(false)
    {
        return Err(DtekDataApiError::invalid_response());
    }

    for line in lines {
        if !line.is_object()
            || required_str(line, "id")?.trim().is_empty()
            || required_str(line, "label")?.trim().is_empty()
            || required_str(line, "group")? != group
        {
            return Err(DtekDataApiError::invalid_response());
        }
        let _ = optional_str(line, "group_name")?;
        let sched = required_object(line, "schedule")?;
        if !required_bool(sched, "context_only")? {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    Ok(())
}

fn validate_optional_timestamp(body: &Value, field: &str) -> Result<(), DtekDataApiError> {
    let Some(value) = optional_str(body, field)? else {
        return Ok(());
    };
    let matches_pattern = ISO_TIMESTAMP_RE
        .as_ref()
        .is_some_and(|re| re.is_match(value));
    if !matches_pattern || DateTime::parse_from_rfc3339(value).is_err() {
        return Err(DtekDataApiError::invalid_response());
    }
    Ok(())
}

fn validate_pending(
    body: &Value,
    source_id: &str,
    settlement: &str,
    street: &str,
    building: Option<&str>,
) -> Result<(), DtekDataApiError> {
    if required_str(body, "code")? != "collection_pending"
        || !required_bool(body, "reads_use_cache")?
        || required_str(body, "source_id")? != source_id
        || required_str(body, "settlement")? != settlement
        || required_str(body, "street")? != street
    {
        return Err(DtekDataApiError::invalid_response());
    }
    if let Some(b) = building {
        if required_str(body, "building")? != b {
            return Err(DtekDataApiError::invalid_response());
        }
    }
    Ok(())
}

fn validate_source_response(body: &Value, source_id: &str) -> Result<(), DtekDataApiError> {
    if required_str(body, "source_id")? != source_id || !required_bool(body, "reads_use_cache")? {
        return Err(DtekDataApiError::invalid_response());
    }
    Ok(())
}

fn deserialize_runtime<T: DeserializeOwned>(body: &Value) -> Result<T, DtekDataApiError> {
    if !body.is_object() {
        return Err(DtekDataApiError::invalid_response());
    }
    serde_json::from_value(body.clone()).map_err(|_| DtekDataApiError::invalid_response())
}

fn required_object<'a>(body: &'a Value, field: &str) -> Result<&'a Value, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .filter(|v| v.is_object())
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_array<'a>(body: &'a Value, field: &str) -> Result<&'a Vec<Value>, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_array)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_str<'a>(body: &'a Value, field: &str) -> Result<&'a str, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_str)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn optional_str<'a>(body: &'a Value, field: &str) -> Result<Option<&'a str>, DtekDataApiError> {
    let Some(obj) = body.as_object() else {
        return Err(DtekDataApiError::invalid_response());
    };
    let Some(val) = obj.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    val.as_str()
        .map(Some)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_positive_i64(body: &Value, field: &str) -> Result<i64, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_non_negative_i64(body: &Value, field: &str) -> Result<i64, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_i64)
        .filter(|&n| n >= 0)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_count(body: &Value, field: &str) -> Result<i32, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|&n| n >= 0)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_bool(body: &Value, field: &str) -> Result<bool, DtekDataApiError> {
    body.as_object()
        .and_then(|o| o.get(field))
        .and_then(Value::as_bool)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_offset(body: &Value) -> Result<Option<i32>, DtekDataApiError> {
    let Some(val) = body.as_object().and_then(|o| o.get("next_offset")) else {
        return Err(DtekDataApiError::invalid_response());
    };
    if val.is_null() {
        return Ok(None);
    }
    val.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|&n| n >= 0)
        .map(Some)
        .ok_or_else(DtekDataApiError::invalid_response)
}

fn required_unique_string_array<'a>(
    body: &'a Value,
    field: &str,
) -> Result<Vec<&'a str>, DtekDataApiError> {
    let arr = required_array(body, field)?;
    let mut values = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(DtekDataApiError::invalid_response());
        };
        if !seen.insert(s) {
            return Err(DtekDataApiError::invalid_response());
        }
        values.push(s);
    }
    Ok(values)
}

fn is_valid_opaque_id(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Strict hyphenated 36-char UUID parser matching C# `Guid.TryParseExact(s, "D")`.
fn parse_strict_uuid_d(raw: &str) -> Option<Uuid> {
    if raw.len() != 36 {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.get(8) != Some(&b'-')
        || bytes.get(13) != Some(&b'-')
        || bytes.get(18) != Some(&b'-')
        || bytes.get(23) != Some(&b'-')
    {
        return None;
    }
    Uuid::parse_str(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::test_clock::MockClock;
    use chrono::TimeZone;
    use dtek_core::models::data_api::{DtekDataApiImportAddress, DtekDataApiImportedSubscription};
    use reqwest::redirect::Policy;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "dtek_service_abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

    fn no_redirect_http() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(Policy::none())
            .build()
            .unwrap()
    }

    fn setup_reply() -> Value {
        json!({
            "source_id": "dtek-kyiv", "settlement": "", "street": "Хрещатик", "building": "15",
            "persisted": false, "reads_use_cache": false,
            "last_checked_at": "2026-12-12T20:00:00Z",
            "state": {
                "address": {"source_id": "dtek-kyiv", "settlement": "", "street": "Хрещатик", "building": "15"},
                "address_available": true,
                "lines": [
                    {"id": "a", "label": "Перша", "group": "GPV19.1"},
                    {"id": "b", "label": "Резервна", "group": "GPV2.2"}
                ]
            }
        })
    }

    #[tokio::test]
    async fn building_catalog_accepts_live_and_cached_pages_but_checks_identity(
    ) -> anyhow::Result<()> {
        for (cache, street, valid) in [
            (json!(false), "шосе Харківське", true),
            (json!(true), "шосе Харківське", true),
            (json!(false), "вул. Нова", false),
            (json!("false"), "шосе Харківське", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/integrations/v1/catalog/buildings"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "source_id":"dtek-kyiv","settlement":"","street":street,
                    "buildings":["61","61/А"],"total":2,"next_offset":null,"reads_use_cache":cache
                })))
                .expect(1)
                .mount(&server)
                .await;
            let client = DtekDataApiClient::for_http_test(
                no_redirect_http(),
                &server.uri(),
                TOKEN,
                MAXIMUM_RESPONSE_BYTES,
                None,
                SystemClock::shared(),
            )?;
            let result = client
                .get_buildings(
                    "dtek-kyiv",
                    "",
                    "шосе Харківське",
                    "61",
                    CatalogPage {
                        limit: 100,
                        offset: 0,
                    },
                    CancellationToken::new(),
                )
                .await;
            assert_eq!(result.is_ok(), valid);
            if valid {
                assert_eq!(result?.buildings, ["61", "61/А"]);
            }
        }
        Ok(())
    }

    async fn setup_server(
        cached: Option<Value>,
        live: Option<(u16, Value)>,
    ) -> anyhow::Result<(MockServer, DtekDataApiClient)> {
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        let mut addresses = Vec::new();
        if let Some(mut saved) = cached {
            let mut address = saved["state"]["address"].clone();
            address["address_id"] = json!("known");
            saved["address_id"] = json!("known");
            saved["catalog_presence"] = json!({"status":"present"});
            addresses.push(address);
            Mock::given(method("GET"))
                .and(path("/api/integrations/v1/states/known"))
                .respond_with(ResponseTemplate::new(200).set_body_json(saved))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/addresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": addresses.len(), "addresses": addresses, "next_offset": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        if let Some((status, body)) = live {
            Mock::given(method("GET"))
                .and(path("/api/integrations/v1/catalog/building-state"))
                .and(query_param("source_id", "dtek-kyiv"))
                .and(query_param("settlement", ""))
                .and(query_param("street", "Хрещатик"))
                .and(query_param("building", "15"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }
        let api = DtekDataApiClient::for_http_test(
            no_redirect_http(),
            &server.uri(),
            TOKEN,
            MAXIMUM_RESPONSE_BYTES,
            None,
            SystemClock::shared(),
        )?;
        Ok((server, api))
    }

    async fn setup_lookup(
        api: &DtekDataApiClient,
    ) -> Result<Option<DtekDataApiSubscription>, DataApiClientError> {
        api.get_setup_address_state("dtek-kyiv", "", "Хрещатик", "15", CancellationToken::new())
            .await
    }

    #[tokio::test]
    async fn setup_address_reads_live_lines_without_creating_a_subscription() -> anyhow::Result<()>
    {
        let body = setup_reply();
        let (server, api) = setup_server(None, Some((200, body.clone()))).await?;
        let row = setup_lookup(&api)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no state"))?;
        assert_eq!(row.state.as_ref(), Some(&body["state"]));
        assert_eq!(row.last_checked_at.as_deref(), Some("2026-12-12T20:00:00Z"));
        assert_eq!(row.id, 0);
        assert!(row.address_id.is_none());
        let requests = server.received_requests().await.unwrap_or_default();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        Ok(())
    }

    #[tokio::test]
    async fn setup_address_uses_only_confirmed_cache_and_preserves_live_freshness(
    ) -> anyhow::Result<()> {
        let mut saved = setup_reply();
        saved["is_stale"] = json!(false);
        let (_server, api) = setup_server(Some(saved.clone()), None).await?;
        assert_eq!(
            setup_lookup(&api)
                .await?
                .and_then(|r| r.address_id)
                .as_deref(),
            Some("known")
        );

        let mut stale = saved.clone();
        stale["is_stale"] = json!(true);
        let mut contextual = saved;
        contextual["state"]["lines"][1]["schedule"] = json!({"context_only":true});
        for cached in [stale, contextual] {
            let mut live = setup_reply();
            live["is_stale"] = json!(false);
            live["availability"] = json!("available");
            live["data_status"] = json!({"status":"current", "message":"Актуальні дані"});
            live["state"]["schedule_status"] = json!({
                "availability":"unavailable", "reason":"schedule_not_published", "message":"Години ще невідомі"
            });
            let (_server, api) = setup_server(Some(cached), Some((200, live.clone()))).await?;
            let row = setup_lookup(&api)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no state"))?;
            assert_eq!(row.state.as_ref(), Some(&live["state"]));
            assert!(!row.is_stale);
            assert_eq!(row.availability.as_deref(), Some("available"));
            assert_eq!(
                row.data_status.map(|s| s.status).as_deref(),
                Some("current")
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn setup_address_rejects_unverified_live_lines() -> anyhow::Result<()> {
        for (field, value) in [
            ("is_stale", json!(true)),
            ("availability", json!("waiting")),
            ("availability", json!("invalid")),
            ("availability", json!("unavailable")),
            (
                "state",
                json!({"address": setup_reply()["state"]["address"], "address_available":false, "lines":[{"group":"GPV19.1"}]}),
            ),
        ] {
            let mut body = setup_reply();
            body[field] = value;
            let (_server, api) = setup_server(None, Some((200, body))).await?;
            assert!(setup_lookup(&api).await?.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn setup_address_rejects_mismatches_and_handles_pending_and_errors() -> anyhow::Result<()>
    {
        for prefix in ["", "/state/address"] {
            for key in ["source_id", "settlement", "street", "building"] {
                let mut body = setup_reply();
                *body
                    .pointer_mut(&format!("{prefix}/{key}"))
                    .ok_or_else(|| anyhow::anyhow!("missing fixture field"))? = json!("wrong");
                let (_server, api) = setup_server(None, Some((200, body))).await?;
                assert!(
                    matches!(setup_lookup(&api).await, Err(err) if err.classification() == Some("invalid_response"))
                );
            }
        }
        let mut pending = setup_reply()["state"]["address"].clone();
        pending["code"] = json!("collection_pending");
        pending["reads_use_cache"] = json!(true);
        let (_server, api) = setup_server(None, Some((202, pending.clone()))).await?;
        assert!(setup_lookup(&api).await?.is_none());
        pending["building"] = json!("16");
        let (_server, api) = setup_server(None, Some((202, pending))).await?;
        assert!(setup_lookup(&api).await.is_err());
        let (_server, api) = setup_server(
            None,
            Some((404, json!({"detail":{"code":"building_not_found"}}))),
        )
        .await?;
        assert!(
            matches!(setup_lookup(&api).await, Err(err) if err.classification() == Some("building_not_found"))
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_base_urls_and_tokens_without_echoing_secrets() {
        let http = no_redirect_http();
        for bad_url in [
            "http://example.invalid",
            "//example.invalid/",
            "relative/path",
            "https://user:password@example.invalid/",
            "https://example.invalid/?token=secret",
            "https://example.invalid/#fragment",
            "https://example.invalid/ path",
            r"https://example.invalid\other/",
        ] {
            let err = DtekDataApiClient::with_http_client(
                http.clone(),
                bad_url,
                TOKEN,
                MAXIMUM_RESPONSE_BYTES,
                None,
                SystemClock::shared(),
            )
            .unwrap_err();
            assert!(!err.to_string().contains(bad_url));
            assert!(!err.to_string().contains(TOKEN));
        }

        for bad_token in [
            "",
            "secret",
            "dtek_service_abcdefghijklmnopqrstuvwxyz0123456789ABCDEF",
            "dtek_service_abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH",
            "dtek_service_abcdefghijklmnopqrstuvwxyz0123456789ABCDEF!",
        ] {
            let err = DtekDataApiClient::with_http_client(
                http.clone(),
                "https://power-api.example.invalid/",
                bad_token,
                MAXIMUM_RESPONSE_BYTES,
                None,
                SystemClock::shared(),
            )
            .unwrap_err();
            if !bad_token.is_empty() {
                assert!(!err.to_string().contains(bad_token));
            }
        }
    }

    #[tokio::test]
    async fn wiremock_rejects_redirects_and_oversize_responses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/telegram/bot"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", "https://evil.example/"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/telegram/bot"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(2048)))
            .mount(&server)
            .await;

        let api = DtekDataApiClient::for_http_test(
            no_redirect_http(),
            &server.uri(),
            TOKEN,
            1024,
            None,
            SystemClock::shared(),
        )
        .unwrap();

        let err1 = api
            .get_bot_metadata(CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err1.classification(), Some("redirect_rejected"));

        let err2 = api
            .get_bot_metadata(CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err2.classification(), Some("response_too_large"));
    }

    #[tokio::test]
    async fn wiremock_rate_limit_stops_subsequent_calls_until_retry_after_expires() {
        let server = MockServer::start().await;
        let clock = MockClock::new(Utc.with_ymd_and_hms(2026, 10, 21, 16, 0, 0).unwrap());

        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/telegram/users/123"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "17")
                    .set_body_string(r#"{"detail":"Too many requests"}"#),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/telegram/bot"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"username":"bot","bot_id":999,"shared_subscriptions":true}"#,
                ),
            )
            .mount(&server)
            .await;

        let api = DtekDataApiClient::for_http_test(
            no_redirect_http(),
            &server.uri(),
            TOKEN,
            MAXIMUM_RESPONSE_BYTES,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        let err = api
            .get_user(123, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.classification(), Some("rate_limited"));

        clock.advance(Duration::from_secs(16));
        let blocked = api
            .get_bootstrap(CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(blocked.classification(), Some("rate_limited"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        clock.advance(Duration::from_secs(1));
        let meta = api
            .get_bot_metadata(CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(meta.bot_id, Some(999));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn wiremock_change_feed_cursor_and_import_conflict_work() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/telegram/changes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "epoch": 5,
                "reset": false,
                "regional_cursor": 12,
                "address_cursor": 9,
                "regions": [{ "source_id": "dtek-kyiv", "snapshot_id": 12 }],
                "addresses": [{ "address_id": "abc123", "cursor": 7, "event_id": "opaque" }]
            })))
            .mount(&server)
            .await;

        let conflict_report = DtekDataApiImportResult {
            telegram_id: 123,
            user_id: Some(42),
            dry_run: false,
            can_apply: false,
            address_limit: 3,
            existing_address_count: 3,
            resulting_address_count: 4,
            issues: vec![dtek_core::models::data_api::DtekDataApiImportIssue {
                code: "address_limit_reached".to_owned(),
                ..Default::default()
            }],
            subscriptions: vec![DtekDataApiImportedSubscription {
                external_ids: vec!["S1".to_owned()],
                source_id: "dtek-kyiv".to_owned(),
                settlement: String::new(),
                street: "Street".to_owned(),
                building: "1".to_owned(),
                label: "Home".to_owned(),
                enabled: true,
                user_subscription_id: None,
                address_id: None,
                action: "create".to_owned(),
                catalog_presence: Some(DtekDataApiCatalogPresence {
                    status: "present".to_owned(),
                }),
            }],
        };
        Mock::given(method("POST"))
            .and(path(
                "/api/integrations/v1/telegram/users/123/subscriptions/import",
            ))
            .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                "detail": conflict_report
            })))
            .mount(&server)
            .await;

        let api = DtekDataApiClient::for_http_test(
            no_redirect_http(),
            &server.uri(),
            TOKEN,
            MAXIMUM_RESPONSE_BYTES,
            None,
            SystemClock::shared(),
        )
        .unwrap();

        let page = api
            .get_telegram_changes(
                Some(&DataApiChangeCursor {
                    epoch: 5,
                    regional: 9,
                    address: 3,
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(page.cursor.regional, 12);
        assert_eq!(page.regions.len(), 1);
        assert_eq!(page.addresses[0].target, "abc123");

        let import_req = DtekDataApiImportRequest {
            dry_run: false,
            addresses: vec![DtekDataApiImportAddress {
                source_id: "dtek-kyiv".to_owned(),
                settlement: String::new(),
                street: "Street".to_owned(),
                building: "1".to_owned(),
                label: "Home".to_owned(),
                enabled: true,
                external_ids: vec!["S1".to_owned()],
            }],
        };
        let report = api
            .import_subscriptions(123, &import_req, CancellationToken::new())
            .await
            .unwrap();
        assert!(!report.can_apply);
        assert_eq!(report.issues[0].code, "address_limit_reached");
    }

    #[tokio::test]
    async fn debug_formatting_redacts_service_token_and_oe_region_schedule_works(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/integrations/v1/sources/oe-lviv/schedule"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "source_id": "oe-lviv",
                "region": "lviv",
                "affiliation": "Львівобленерго",
                "source_url": "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Lvivoblenerho.json",
                "observed_at": "2026-10-21T10:00:00Z",
                "snapshot_id": 42,
                "is_stale": false,
                "preset": { "sch_names": { "GPV1.1": "Група 1.1" } },
                "fact": { "today": 1761004800, "data": { "1761004800": { "GPV1.1": { "1": "yes" } } } },
                "messages": [],
                "reads_use_cache": true
            })))
            .mount(&server)
            .await;

        let api = DtekDataApiClient::for_http_test(
            no_redirect_http(),
            &server.uri(),
            TOKEN,
            MAXIMUM_RESPONSE_BYTES,
            None,
            SystemClock::shared(),
        )?;

        let debug_str = format!("{api:?}");
        assert!(
            !debug_str.contains(TOKEN),
            "Debug output must never expose service token"
        );

        let schedule = api.get_region("oe-lviv", CancellationToken::new()).await?;
        assert_eq!(schedule.source_id, "oe-lviv");
        assert!(schedule.fact.is_object());
        Ok(())
    }
}
