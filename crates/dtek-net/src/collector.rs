use std::sync::Arc;

use async_trait::async_trait;
use dtek_core::config::{TelegramAddressWebAppOptions, TelegramChannelOutageBotOptions};
use dtek_core::models::bot_state::{
    DtekAddressLookupRequest, DtekHouseCandidatesResult, DtekRegionSnapshot,
    DtekValueCandidatesResult,
};
use dtek_core::regions::is_oe_region;
use tokio_util::sync::CancellationToken;

use crate::coordinator::{CoordinatorError, DtekRequestCoordinator};
use crate::data_api::address_client::{
    AddressGroupQuery, AddressGroupResolutionResult, DataApiAddressClient, GroupCandidatesResult,
    HouseCandidatesResult, StreetCatalogResult, ValueCandidatesResult,
};
use crate::error::CollectorError;
use crate::mykolaiv::{
    is_mykolaiv_source, MykolaivAddressQuery, MykolaivClient, MykolaivSnapshotRequest,
};

const SCHEDULE_ONLY_WORKER_MESSAGE: &str = "Для цього регіону доступні лише графіки за групою.";
const SCHEDULE_ONLY_WEBAPP_MESSAGE: &str =
    "Для цього регіону доступні графіки за групою без пошуку адреси.";
const OE_GROUP_REQUIRES_DATA_API_MESSAGE: &str =
    "Графіки цього регіону доступні через центральний сервіс даних.";

/// Parameters for `ScheduleCollector::fetch_region_snapshot`.
#[derive(Debug, Clone)]
pub struct RegionSnapshotRequest<'a> {
    pub region_id: &'a str,
    pub source_url: &'a str,
    pub region_affiliation: Option<&'a str>,
    pub include_city: bool,
    pub lookups: &'a [DtekAddressLookupRequest],
    pub options: &'a TelegramChannelOutageBotOptions,
    pub base_data_directory: &'a str,
}

/// Parameters for street candidate queries across `ScheduleCollector` and `AddressCollector`.
#[derive(Debug, Clone, Copy)]
pub struct StreetCandidatesQuery<'a> {
    pub region_id: &'a str,
    pub source_url: &'a str,
    pub include_city: bool,
    pub city: &'a str,
}

/// Parameters for house candidate queries across `ScheduleCollector` and `AddressCollector`.
#[derive(Debug, Clone, Copy)]
pub struct HouseCandidatesQuery<'a> {
    pub region_id: &'a str,
    pub source_url: &'a str,
    pub include_city: bool,
    pub city: &'a str,
    pub street: &'a str,
}

/// Parameters for `AddressCollector::resolve_address_group`.
#[derive(Debug, Clone)]
pub struct AddressGroupRequest<'a> {
    pub region_id: &'a str,
    pub source_url: &'a str,
    pub include_city: bool,
    pub city: &'a str,
    pub street: &'a str,
    pub house: &'a str,
    pub options: &'a TelegramAddressWebAppOptions,
}

/// Pluggable worker schedule & address collector interface (ADR-002).
///
/// Matches C# `IDtekScheduleCollector` so callers can switch seamlessly between the central
/// Data API, native Mykolaiv REST API, or a future direct DTEK browser scraper plugin without
/// changing any call sites.
#[async_trait]
pub trait ScheduleCollector: Send + Sync {
    async fn warm_up(
        &self,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CollectorError>;

    async fn fetch_region_snapshot(
        &self,
        request: &RegionSnapshotRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<DtekRegionSnapshot, CollectorError>;

    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError>;

    async fn fetch_street_candidates(
        &self,
        query: StreetCandidatesQuery<'_>,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError>;

    async fn fetch_house_candidates(
        &self,
        query: HouseCandidatesQuery<'_>,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<DtekHouseCandidatesResult, CollectorError>;
}

/// Pluggable WebApp address & group collector interface (ADR-002).
///
/// Matches C# `DtekAddressBrowserClient` public surface so `dtek-webapp` stays completely
/// decoupled from direct browser scraping.
#[async_trait]
pub trait AddressCollector: Send + Sync {
    async fn fetch_street_catalog(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<StreetCatalogResult, CollectorError>;

    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError>;

    async fn fetch_street_candidates(
        &self,
        query: StreetCandidatesQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError>;

    async fn fetch_house_candidates(
        &self,
        query: HouseCandidatesQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<HouseCandidatesResult, CollectorError>;

    async fn fetch_group_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<GroupCandidatesResult, CollectorError>;

    async fn resolve_address_group(
        &self,
        request: &AddressGroupRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<AddressGroupResolutionResult, CollectorError>;
}

/// Explicit ADR-002 placeholder hook for direct DTEK Chromium scraping.
///
/// Every direct-scraping operation returns `CollectorError::DirectScrapingNotImplemented` with the
/// region id and operation name so operators immediately see why a non-Data-API / non-Mykolaiv
/// request cannot execute until a custom `ScheduleCollector` / `AddressCollector` plugin is wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct DirectDtekScraperPlaceholder;

impl DirectDtekScraperPlaceholder {
    pub fn new() -> Self {
        Self
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self)
    }
}

#[async_trait]
impl ScheduleCollector for DirectDtekScraperPlaceholder {
    async fn warm_up(
        &self,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_directory: &str,
        _cancel: &CancellationToken,
    ) -> Result<(), CollectorError> {
        Ok(())
    }

    async fn fetch_region_snapshot(
        &self,
        request: &RegionSnapshotRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<DtekRegionSnapshot, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: request.region_id.to_string(),
            operation: "fetch_region_snapshot",
        })
    }

    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        _source_url: &str,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_directory: &str,
        _cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: region_id.to_string(),
            operation: "fetch_city_candidates",
        })
    }

    async fn fetch_street_candidates(
        &self,
        query: StreetCandidatesQuery<'_>,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_directory: &str,
        _cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: query.region_id.to_string(),
            operation: "fetch_street_candidates",
        })
    }

    async fn fetch_house_candidates(
        &self,
        query: HouseCandidatesQuery<'_>,
        _options: &TelegramChannelOutageBotOptions,
        _base_data_directory: &str,
        _cancel: &CancellationToken,
    ) -> Result<DtekHouseCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: query.region_id.to_string(),
            operation: "fetch_house_candidates",
        })
    }
}

#[async_trait]
impl AddressCollector for DirectDtekScraperPlaceholder {
    async fn fetch_street_catalog(
        &self,
        region_id: &str,
        _source_url: &str,
        _options: &TelegramAddressWebAppOptions,
        _cancel: &CancellationToken,
    ) -> Result<StreetCatalogResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: region_id.to_string(),
            operation: "fetch_street_catalog",
        })
    }

    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        _source_url: &str,
        _options: &TelegramAddressWebAppOptions,
        _cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: region_id.to_string(),
            operation: "fetch_city_candidates",
        })
    }

    async fn fetch_street_candidates(
        &self,
        query: StreetCandidatesQuery<'_>,
        _options: &TelegramAddressWebAppOptions,
        _cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: query.region_id.to_string(),
            operation: "fetch_street_candidates",
        })
    }

    async fn fetch_house_candidates(
        &self,
        query: HouseCandidatesQuery<'_>,
        _options: &TelegramAddressWebAppOptions,
        _cancel: &CancellationToken,
    ) -> Result<HouseCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: query.region_id.to_string(),
            operation: "fetch_house_candidates",
        })
    }

    async fn fetch_group_candidates(
        &self,
        region_id: &str,
        _source_url: &str,
        _options: &TelegramAddressWebAppOptions,
        _cancel: &CancellationToken,
    ) -> Result<GroupCandidatesResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: region_id.to_string(),
            operation: "fetch_group_candidates",
        })
    }

    async fn resolve_address_group(
        &self,
        request: &AddressGroupRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<AddressGroupResolutionResult, CollectorError> {
        Err(CollectorError::DirectScrapingNotImplemented {
            region_id: request.region_id.to_string(),
            operation: "resolve_address_group",
        })
    }
}

/// Worker `ScheduleCollector` routing Mykolaiv REST endpoints natively and delegating direct
/// DTEK origins to a pluggable `ScheduleCollector` (defaulting to `DirectDtekScraperPlaceholder`).
pub struct CompositeScheduleCollector {
    mykolaiv: MykolaivClient,
    direct_fallback: Arc<dyn ScheduleCollector>,
}

impl CompositeScheduleCollector {
    pub fn new(mykolaiv: MykolaivClient) -> Self {
        Self {
            mykolaiv,
            direct_fallback: DirectDtekScraperPlaceholder::shared(),
        }
    }

    pub fn with_direct_fallback(
        mykolaiv: MykolaivClient,
        direct_fallback: Arc<dyn ScheduleCollector>,
    ) -> Self {
        Self {
            mykolaiv,
            direct_fallback,
        }
    }
}

#[async_trait]
impl ScheduleCollector for CompositeScheduleCollector {
    async fn warm_up(
        &self,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<(), CollectorError> {
        self.direct_fallback
            .warm_up(options, base_data_directory, cancel)
            .await
    }

    async fn fetch_region_snapshot(
        &self,
        request: &RegionSnapshotRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<DtekRegionSnapshot, CollectorError> {
        if request.source_url.trim().is_empty() {
            return Ok(DtekRegionSnapshot::failed(format!(
                "Region source URL is empty for region '{}'.",
                request.region_id
            )));
        }
        if is_mykolaiv_source(request.source_url) {
            return self
                .mykolaiv
                .fetch_region_snapshot(
                    MykolaivSnapshotRequest {
                        region_id: request.region_id,
                        source_url: request.source_url,
                        region_affiliation: request.region_affiliation,
                        include_city: request.include_city,
                        lookups: request.lookups,
                        fetch_timeout_seconds: request.options.fetch_timeout_seconds,
                    },
                    cancel,
                )
                .await;
        }
        self.direct_fallback
            .fetch_region_snapshot(request, cancel)
            .await
    }

    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError> {
        if is_oe_region(Some(region_id)) {
            return Ok(DtekValueCandidatesResult {
                success: false,
                error: Some(SCHEDULE_ONLY_WORKER_MESSAGE.to_string()),
                values: Vec::new(),
            });
        }
        if source_url.trim().is_empty() {
            return Ok(DtekValueCandidatesResult {
                success: false,
                error: Some(format!(
                    "Region source URL is empty for region '{region_id}'."
                )),
                values: Vec::new(),
            });
        }
        if is_mykolaiv_source(source_url) {
            return self
                .mykolaiv
                .fetch_worker_city_candidates(source_url, options.fetch_timeout_seconds, cancel)
                .await;
        }
        self.direct_fallback
            .fetch_city_candidates(region_id, source_url, options, base_data_directory, cancel)
            .await
    }

    async fn fetch_street_candidates(
        &self,
        query: StreetCandidatesQuery<'_>,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError> {
        if is_oe_region(Some(query.region_id)) {
            return Ok(DtekValueCandidatesResult {
                success: false,
                error: Some(SCHEDULE_ONLY_WORKER_MESSAGE.to_string()),
                values: Vec::new(),
            });
        }
        if query.source_url.trim().is_empty() {
            return Ok(DtekValueCandidatesResult {
                success: false,
                error: Some(format!(
                    "Region source URL is empty for region '{}'.",
                    query.region_id
                )),
                values: Vec::new(),
            });
        }
        if is_mykolaiv_source(query.source_url) {
            return self
                .mykolaiv
                .fetch_worker_street_candidates(
                    query.source_url,
                    query.include_city,
                    query.city,
                    options.fetch_timeout_seconds,
                    cancel,
                )
                .await;
        }
        self.direct_fallback
            .fetch_street_candidates(query, options, base_data_directory, cancel)
            .await
    }

    async fn fetch_house_candidates(
        &self,
        query: HouseCandidatesQuery<'_>,
        options: &TelegramChannelOutageBotOptions,
        base_data_directory: &str,
        cancel: &CancellationToken,
    ) -> Result<DtekHouseCandidatesResult, CollectorError> {
        if is_oe_region(Some(query.region_id)) {
            return Ok(DtekHouseCandidatesResult {
                success: false,
                error: Some(SCHEDULE_ONLY_WORKER_MESSAGE.to_string()),
                houses: Vec::new(),
            });
        }
        if query.source_url.trim().is_empty() {
            return Ok(DtekHouseCandidatesResult {
                success: false,
                error: Some(format!(
                    "Region source URL is empty for region '{}'.",
                    query.region_id
                )),
                houses: Vec::new(),
            });
        }
        if query.street.trim().is_empty() {
            return Ok(DtekHouseCandidatesResult {
                success: false,
                error: Some("Street is empty.".to_string()),
                houses: Vec::new(),
            });
        }
        if is_mykolaiv_source(query.source_url) {
            return self
                .mykolaiv
                .fetch_worker_house_candidates(
                    query.source_url,
                    query.include_city,
                    query.city,
                    query.street,
                    options.fetch_timeout_seconds,
                    cancel,
                )
                .await;
        }
        self.direct_fallback
            .fetch_house_candidates(query, options, base_data_directory, cancel)
            .await
    }
}

// The central integration catalog serves DTEK and schedule-only feeds,
// but not the native Mykolaiv adapter. Only the configured operator origin
// may use the existing proxy-backed native path when Data API is enabled.
fn use_catalog_api(enabled: bool, region: &str, source: &str) -> bool {
    enabled
        && !(region.eq_ignore_ascii_case("mykolaiv_obl")
            && source
                .trim_end_matches('/')
                .eq_ignore_ascii_case("https://off.energy.mk.ua"))
}

/// Routes Mini App queries to the integration catalog or the native operator client.
pub struct CompositeAddressCollector {
    data_api: DataApiAddressClient,
    mykolaiv: MykolaivClient,
    coordinator: Arc<DtekRequestCoordinator>,
    direct_fallback: Arc<dyn AddressCollector>,
}

impl CompositeAddressCollector {
    pub fn new(
        data_api: DataApiAddressClient,
        mykolaiv: MykolaivClient,
        coordinator: Arc<DtekRequestCoordinator>,
    ) -> Self {
        Self {
            data_api,
            mykolaiv,
            coordinator,
            direct_fallback: DirectDtekScraperPlaceholder::shared(),
        }
    }

    pub fn with_direct_fallback(
        data_api: DataApiAddressClient,
        mykolaiv: MykolaivClient,
        coordinator: Arc<DtekRequestCoordinator>,
        direct_fallback: Arc<dyn AddressCollector>,
    ) -> Self {
        Self {
            data_api,
            mykolaiv,
            coordinator,
            direct_fallback,
        }
    }
}

#[async_trait]
impl AddressCollector for CompositeAddressCollector {
    async fn fetch_street_catalog(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<StreetCatalogResult, CollectorError> {
        if is_oe_region(Some(region_id)) {
            return Ok(StreetCatalogResult::failed(SCHEDULE_ONLY_WEBAPP_MESSAGE));
        }
        if use_catalog_api(options.data_api_enabled, region_id, source_url) {
            return Ok(self
                .data_api
                .fetch_street_catalog(region_id, options, cancel)
                .await?);
        }
        if source_url.trim().is_empty() {
            return Ok(StreetCatalogResult::failed(format!(
                "Region source URL is empty for region '{region_id}'."
            )));
        }
        check_coordinator(&self.coordinator, source_url)?;
        if is_mykolaiv_source(source_url) {
            return self
                .mykolaiv
                .fetch_street_catalog(source_url, options.fetch_timeout_seconds, cancel)
                .await;
        }
        self.direct_fallback
            .fetch_street_catalog(region_id, source_url, options, cancel)
            .await
    }

    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError> {
        if is_oe_region(Some(region_id)) {
            return Ok(ValueCandidatesResult::failed(SCHEDULE_ONLY_WEBAPP_MESSAGE));
        }
        if use_catalog_api(options.data_api_enabled, region_id, source_url) {
            return Ok(self
                .data_api
                .fetch_city_candidates(region_id, options, cancel)
                .await?);
        }
        if source_url.trim().is_empty() {
            return Ok(ValueCandidatesResult::failed(format!(
                "Region source URL is empty for region '{region_id}'."
            )));
        }
        check_coordinator(&self.coordinator, source_url)?;
        if is_mykolaiv_source(source_url) {
            return self
                .mykolaiv
                .fetch_city_candidates(source_url, options.fetch_timeout_seconds, cancel)
                .await;
        }
        self.direct_fallback
            .fetch_city_candidates(region_id, source_url, options, cancel)
            .await
    }

    async fn fetch_street_candidates(
        &self,
        query: StreetCandidatesQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError> {
        if is_oe_region(Some(query.region_id)) {
            return Ok(ValueCandidatesResult::failed(SCHEDULE_ONLY_WEBAPP_MESSAGE));
        }
        if use_catalog_api(options.data_api_enabled, query.region_id, query.source_url) {
            return Ok(self
                .data_api
                .fetch_street_candidates(
                    query.region_id,
                    query.include_city,
                    query.city,
                    options,
                    cancel,
                )
                .await?);
        }
        if query.source_url.trim().is_empty() {
            return Ok(ValueCandidatesResult::failed(format!(
                "Region source URL is empty for region '{}'.",
                query.region_id
            )));
        }
        check_coordinator(&self.coordinator, query.source_url)?;
        if is_mykolaiv_source(query.source_url) {
            return self
                .mykolaiv
                .fetch_street_candidates(
                    query.source_url,
                    query.include_city,
                    query.city,
                    options.fetch_timeout_seconds,
                    cancel,
                )
                .await;
        }
        self.direct_fallback
            .fetch_street_candidates(query, options, cancel)
            .await
    }

    async fn fetch_house_candidates(
        &self,
        query: HouseCandidatesQuery<'_>,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<HouseCandidatesResult, CollectorError> {
        if is_oe_region(Some(query.region_id)) {
            return Ok(HouseCandidatesResult::failed(SCHEDULE_ONLY_WEBAPP_MESSAGE));
        }
        if use_catalog_api(options.data_api_enabled, query.region_id, query.source_url) {
            return Ok(self
                .data_api
                .fetch_house_candidates(
                    query.region_id,
                    query.include_city,
                    query.city,
                    query.street,
                    options,
                    cancel,
                )
                .await?);
        }
        if query.source_url.trim().is_empty() {
            return Ok(HouseCandidatesResult::failed(format!(
                "Region source URL is empty for region '{}'.",
                query.region_id
            )));
        }
        if query.street.trim().is_empty() {
            return Ok(HouseCandidatesResult::failed("Street is empty."));
        }
        check_coordinator(&self.coordinator, query.source_url)?;
        if is_mykolaiv_source(query.source_url) {
            return self
                .mykolaiv
                .fetch_house_candidates(
                    query.source_url,
                    query.include_city,
                    query.city,
                    query.street,
                    options.fetch_timeout_seconds,
                    cancel,
                )
                .await;
        }
        self.direct_fallback
            .fetch_house_candidates(query, options, cancel)
            .await
    }

    async fn fetch_group_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        options: &TelegramAddressWebAppOptions,
        cancel: &CancellationToken,
    ) -> Result<GroupCandidatesResult, CollectorError> {
        if is_oe_region(Some(region_id)) && !options.data_api_enabled {
            return Ok(GroupCandidatesResult::failed(
                OE_GROUP_REQUIRES_DATA_API_MESSAGE,
            ));
        }
        if use_catalog_api(options.data_api_enabled, region_id, source_url) {
            return Ok(self
                .data_api
                .fetch_group_candidates(region_id, options, cancel)
                .await?);
        }
        if source_url.trim().is_empty() {
            return Ok(GroupCandidatesResult::failed(format!(
                "Region source URL is empty for region '{region_id}'."
            )));
        }
        check_coordinator(&self.coordinator, source_url)?;
        if is_mykolaiv_source(source_url) {
            return self
                .mykolaiv
                .fetch_group_candidates(source_url, options.fetch_timeout_seconds, cancel)
                .await;
        }
        self.direct_fallback
            .fetch_group_candidates(region_id, source_url, options, cancel)
            .await
    }

    async fn resolve_address_group(
        &self,
        request: &AddressGroupRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<AddressGroupResolutionResult, CollectorError> {
        if is_oe_region(Some(request.region_id)) {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                SCHEDULE_ONLY_WEBAPP_MESSAGE,
            )));
        }
        if use_catalog_api(
            request.options.data_api_enabled,
            request.region_id,
            request.source_url,
        ) {
            return Ok(self
                .data_api
                .resolve_address_group(
                    AddressGroupQuery {
                        region_id: request.region_id,
                        include_city: request.include_city,
                        city: request.city,
                        street: request.street,
                        house: request.house,
                    },
                    request.options,
                    cancel,
                )
                .await?);
        }
        if request.source_url.trim().is_empty() {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(format!(
                "Region source URL is empty for region '{}'.",
                request.region_id
            ))));
        }
        if request.street.trim().is_empty() || request.house.trim().is_empty() {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                "Street or house is empty.",
            )));
        }
        check_coordinator(&self.coordinator, request.source_url)?;
        if is_mykolaiv_source(request.source_url) {
            return self
                .mykolaiv
                .resolve_address_group(
                    MykolaivAddressQuery {
                        source_url: request.source_url,
                        include_city: request.include_city,
                        city: request.city,
                        street: request.street,
                        house: request.house,
                        fetch_timeout_seconds: request.options.fetch_timeout_seconds,
                    },
                    cancel,
                )
                .await;
        }
        self.direct_fallback
            .resolve_address_group(request, cancel)
            .await
    }
}

fn check_coordinator(
    coordinator: &DtekRequestCoordinator,
    source_url: &str,
) -> Result<(), CollectorError> {
    coordinator
        .check_cooldown(source_url)
        .map_err(|err| match err {
            CoordinatorError::SourceUnavailable(e) => CollectorError::SourceUnavailable(e),
            CoordinatorError::InvalidArgument(e) => CollectorError::InvalidInput(e.to_string()),
            CoordinatorError::Canceled => CollectorError::Canceled,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SystemClock;

    #[tokio::test]
    async fn placeholder_returns_clear_direct_scraping_not_implemented_error() -> anyhow::Result<()>
    {
        let placeholder = DirectDtekScraperPlaceholder::new();
        let cancel = CancellationToken::new();
        let bot_opts = TelegramChannelOutageBotOptions::default();

        placeholder.warm_up(&bot_opts, ".", &cancel).await?;

        let req = RegionSnapshotRequest {
            region_id: "kyiv",
            source_url: "https://www.dtek-kem.com.ua/ua/shutdowns",
            region_affiliation: None,
            include_city: false,
            lookups: &[],
            options: &bot_opts,
            base_data_directory: ".",
        };
        let err = placeholder
            .fetch_region_snapshot(&req, &cancel)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected DirectScrapingNotImplemented"))?;
        assert!(matches!(
            err,
            CollectorError::DirectScrapingNotImplemented {
                ref region_id,
                operation: "fetch_region_snapshot"
            } if region_id == "kyiv"
        ));

        let web_opts = TelegramAddressWebAppOptions::default();
        let addr_req = AddressGroupRequest {
            region_id: "kyiv",
            source_url: "https://www.dtek-kem.com.ua/ua/shutdowns",
            include_city: false,
            city: "",
            street: "вул. Хрещатик",
            house: "1",
            options: &web_opts,
        };
        let err = placeholder
            .resolve_address_group(&addr_req, &cancel)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected DirectScrapingNotImplemented"))?;
        assert!(matches!(
            err,
            CollectorError::DirectScrapingNotImplemented {
                ref region_id,
                operation: "resolve_address_group"
            } if region_id == "kyiv"
        ));
        Ok(())
    }

    #[test]
    fn only_native_mykolaiv_bypasses_the_central_catalog() {
        let url = "https://off.energy.mk.ua/";
        assert!(!use_catalog_api(true, "mykolaiv_obl", url));
        assert!(!use_catalog_api(
            true,
            "MYKOLAIV_OBL",
            "https://off.energy.mk.ua"
        ));
        assert!(use_catalog_api(true, "mykolaiv_eos", url));
        assert!(use_catalog_api(true, "kyiv", url));
        assert!(use_catalog_api(
            true,
            "mykolaiv_obl",
            "https://off.energy.mk.ua.invalid/"
        ));
        assert!(use_catalog_api(
            true,
            "mykolaiv_obl",
            "http://off.energy.mk.ua/"
        ));
        assert!(!use_catalog_api(false, "kyiv", url));
    }

    #[tokio::test]
    async fn composite_address_collector_enforces_oe_schedule_only_and_placeholder_hook(
    ) -> anyhow::Result<()> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let data_api = DataApiAddressClient::with_http_client(
            http.clone(),
            8 * 1024 * 1024,
            SystemClock::shared(),
        );
        let coord = Arc::new(DtekRequestCoordinator::new());
        let mykolaiv =
            MykolaivClient::with_http_client(http, SystemClock::shared(), Some(Arc::clone(&coord)));
        let collector = CompositeAddressCollector::new(data_api, mykolaiv, coord);

        let opts = TelegramAddressWebAppOptions::default();
        let cancel = CancellationToken::new();

        // OE region is schedule-only
        let oe = collector
            .fetch_city_candidates("lviv", "", &opts, &cancel)
            .await?;
        assert!(!oe.success);
        assert!(oe
            .error
            .as_deref()
            .is_some_and(|e| e.contains("графіки за групою")));

        // Direct DTEK URL with data_api_enabled=false triggers pluggable placeholder hook
        let err = collector
            .fetch_city_candidates(
                "kyiv",
                "https://www.dtek-kem.com.ua/ua/shutdowns",
                &opts,
                &cancel,
            )
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected DirectScrapingNotImplemented"))?;
        assert!(matches!(
            err,
            CollectorError::DirectScrapingNotImplemented { .. }
        ));
        Ok(())
    }
}
