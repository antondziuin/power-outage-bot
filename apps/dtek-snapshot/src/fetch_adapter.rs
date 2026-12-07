use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use dtek_core::config::{DtekDataApiOptions, GeneratorOptions, TelegramChannelOutageBotOptions};
use dtek_core::regions::source_id_for_region;
use dtek_net::{
    is_mykolaiv_source, CollectorError, DataApiClientError, DirectDtekScraperPlaceholder,
    DtekDataApiClient, DtekDataApiScheduleAdapter, DtekRequestCoordinator, MykolaivClient,
    RegionSnapshotAdapterOptions, RegionSnapshotRequest, ScheduleCollector,
};

use crate::pipeline::{FetchError, SnapshotScheduleFetcher};

/// Production [`SnapshotScheduleFetcher`] supporting:
/// 1. Native Mykolaiv REST API (`off.energy.mk.ua`) via `dtek_net::MykolaivClient`.
/// 2. Central DTEK Data API (when `DtekDataApi:Enabled=true`) via `dtek_net::DtekDataApiClient`
///    + `DtekDataApiScheduleAdapter`.
/// 3. Pluggable `dtek_net::ScheduleCollector` hook (ADR-002; defaults to
///    `DirectDtekScraperPlaceholder` when no direct DTEK scraper plugin is supplied).
pub struct NetSnapshotFetcher {
    mykolaiv: MykolaivClient,
    data_api: Option<DtekDataApiClient>,
    direct_collector: Arc<dyn ScheduleCollector>,
    fetch_timeout_seconds: i32,
    base_directory: String,
    worker_compat_options: TelegramChannelOutageBotOptions,
}

impl NetSnapshotFetcher {
    pub fn new(
        generator: &GeneratorOptions,
        data_api_options: Option<&DtekDataApiOptions>,
        base_directory: String,
    ) -> Result<Self, String> {
        let coordinator = Arc::new(DtekRequestCoordinator::new());
        let mykolaiv = MykolaivClient::create(Some(coordinator)).map_err(|e| e.to_string())?;
        let data_api = match data_api_options {
            Some(opts) if opts.enabled => {
                let timeout = Duration::from_secs(
                    u64::try_from(generator.fetch_timeout_seconds.clamp(5, 300)).unwrap_or(120),
                );
                Some(
                    DtekDataApiClient::create(&opts.base_url, &opts.service_token, Some(timeout))
                        .map_err(|e| e.to_string())?,
                )
            }
            _ => None,
        };

        let worker_compat_options = TelegramChannelOutageBotOptions {
            fetch_timeout_seconds: generator.fetch_timeout_seconds,
            region_sources: generator.region_sources.clone(),
            region_affiliations: generator.region_affiliations.clone(),
            ..Default::default()
        };

        Ok(Self {
            mykolaiv,
            data_api,
            direct_collector: DirectDtekScraperPlaceholder::shared(),
            fetch_timeout_seconds: generator.fetch_timeout_seconds,
            base_directory,
            worker_compat_options,
        })
    }

    pub fn with_direct_collector(mut self, collector: Arc<dyn ScheduleCollector>) -> Self {
        self.direct_collector = collector;
        self
    }
}

#[async_trait]
impl SnapshotScheduleFetcher for NetSnapshotFetcher {
    async fn fetch_region_schedule(
        &self,
        region_id: &str,
        source_url: &str,
        region_affiliation: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Option<String>, FetchError> {
        if cancel.is_cancelled() {
            return Err(FetchError::Cancelled);
        }

        if is_mykolaiv_source(source_url) {
            return self
                .mykolaiv
                .fetch_schedule_json(
                    region_id,
                    source_url,
                    region_affiliation,
                    self.fetch_timeout_seconds,
                    &cancel,
                )
                .await
                .map(Some)
                .map_err(map_collector_err);
        }

        if let (Some(api), Some(source_id)) = (&self.data_api, source_id_for_region(region_id)) {
            let region =
                api.get_region(source_id, cancel.clone())
                    .await
                    .map_err(|err| match err {
                        DataApiClientError::Canceled => FetchError::Cancelled,
                        other => FetchError::Failed(other.to_string()),
                    })?;

            let empty_subs = HashMap::new();
            let adapter_opts = RegionSnapshotAdapterOptions {
                region_affiliation,
                ..Default::default()
            };
            let snapshot = DtekDataApiScheduleAdapter::to_legacy_region_snapshot(
                region_id,
                &region,
                &[],
                &empty_subs,
                &adapter_opts,
            );
            if snapshot.success {
                return Ok(non_empty_string(snapshot.schedule_json));
            }
            return Err(FetchError::Failed(snapshot.error.unwrap_or_else(|| {
                "Data API schedule adaptation failed.".to_string()
            })));
        }

        let request = RegionSnapshotRequest {
            region_id,
            source_url,
            region_affiliation,
            include_city: false,
            lookups: &[],
            options: &self.worker_compat_options,
            base_data_directory: &self.base_directory,
        };
        let snapshot = self
            .direct_collector
            .fetch_region_snapshot(&request, &cancel)
            .await
            .map_err(map_collector_err)?;

        if snapshot.success {
            Ok(non_empty_string(snapshot.schedule_json))
        } else {
            Err(FetchError::Failed(snapshot.error.unwrap_or_else(|| {
                "Schedule collector returned no data.".to_string()
            })))
        }
    }
}

fn non_empty_string(s: String) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}

fn map_collector_err(err: CollectorError) -> FetchError {
    match err {
        CollectorError::Canceled => FetchError::Cancelled,
        other => FetchError::Failed(other.to_string()),
    }
}
