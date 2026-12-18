use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use dtek_core::comparers::{
    compare_house_numbers, compare_outage_groups, ordinal_ignore_case_cmp, ordinal_ignore_case_eq,
};
use dtek_core::models::bot_state::{
    DtekAddressLookupRequest, DtekAddressLookupResult, DtekHouseCandidatesResult,
    DtekRegionSnapshot, DtekStreetCatalogResult, DtekValueCandidatesResult,
};
use dtek_core::proxy::ProviderProxy;
use dtek_core::time::{local_day_epoch, utc_to_local_date, KYIV_TZ};
use regex::Regex;
use reqwest::header::{ACCEPT, USER_AGENT};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::clock::{Clock, SystemClock};
use crate::coordinator::{CoordinatorError, DtekRequestCoordinator};
use crate::data_api::address_client::{
    AddressGroupResolutionResult, GroupCandidatesResult, HouseCandidatesResult,
    StreetCatalogResult, ValueCandidatesResult,
};
use crate::error::{CollectorError, DtekSourceUnavailableError};
use crate::http_util::{parse_retry_after_headers, read_bounded_body, BoundedReadError};

/// Official Mykolaivoblenergo REST API host.
pub const MYKOLAIV_HOST: &str = "off.energy.mk.ua";

const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36";
const ADDRESS_CACHE_TTL_SECS: i64 = 20 * 60;
const OUTAGE_CACHE_TTL_SECS: i64 = 2 * 60;

// A single SURE_OFF row can temporarily introduce an entire future day.
// Track the provider's observation time, never the time a cached profile was read.
pub const MYKOLAIV_CONFIRM_SECS: i64 = 60;
#[derive(Clone, Copy, Debug)]
struct TomorrowObservation {
    epoch: i64,
    present: bool,
    first: DateTime<Utc>,
    latest: DateTime<Utc>,
}

impl TomorrowObservation {
    fn observe(
        previous: &mut Option<Self>,
        epoch: i64,
        present: bool,
        at: DateTime<Utc>,
    ) -> Option<bool> {
        if let Some(old) = previous {
            if at < old.latest {
                return None;
            }
            if old.epoch == epoch && old.present == present {
                let confirmed = (at - old.first).num_seconds() >= MYKOLAIV_CONFIRM_SECS;
                if confirmed && (old.latest - old.first).num_seconds() < MYKOLAIV_CONFIRM_SECS {
                    tracing::info!(epoch, present, first = %old.first, checked = %at, "Mykolaiv tomorrow confirmed");
                }
                old.latest = at;
                return confirmed.then_some(present);
            }
        }
        *previous = Some(Self {
            epoch,
            present,
            first: at,
            latest: at,
        });
        None
    }
}
const MAX_SOURCE_CACHE_ENTRIES: usize = 64;
const MAX_STREET_CACHE_ENTRIES: usize = 512;
const MAX_HOUSE_CACHE_ENTRIES: usize = 2048;
const MAX_DOM_OUTAGE_CACHE_ENTRIES: usize = 2048;
const MAX_MYKOLAIV_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const COORDINATOR_PACE_INTERVAL: Duration = Duration::from_millis(750);

static NORMALIZE_GPV_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)GPV\s*([0-9]+)\.([0-9]+)").ok());

static PLAIN_GROUP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9])([0-9]+)\.([0-9]+)(?:[^0-9]|$)").ok());

/// Returns `true` when `source_url` points to Mykolaivoblenergo (`off.energy.mk.ua`).
pub fn is_mykolaiv_source(source_url: &str) -> bool {
    Url::parse(source_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(MYKOLAIV_HOST)))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivFiliyaDto {
    #[serde(default, alias = "Idfilial", alias = "idFilial")]
    idfilial: i32,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivNsDto {
    #[serde(default, alias = "Idnaspunkt", alias = "idNaspunkt")]
    idnaspunkt: i32,
    #[serde(default, alias = "Naznaspunkt", alias = "nazNaspunkt")]
    naznaspunkt: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivStreetDto {
    #[serde(default, alias = "Idstreet", alias = "idStreet")]
    idstreet: i32,
    #[serde(default, alias = "Nazstreet", alias = "nazStreet")]
    nazstreet: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivHouseDto {
    #[serde(default, alias = "Iddom", alias = "idDom")]
    iddom: i32,
    #[serde(default, alias = "Nazdom", alias = "nazDom")]
    nazdom: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivOutageQueueBindingDto {
    #[serde(default, alias = "Outage")]
    outage: Option<MykolaivOutageQueueDto>,
    #[serde(default, alias = "outageType", alias = "OutageType")]
    outage_type: Option<MykolaivOutageTypeDto>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivOutageQueueDto {
    #[serde(default, alias = "Id")]
    id: i32,
    #[serde(default, alias = "Name")]
    name: Option<String>,
    #[serde(default, alias = "typeId", alias = "TypeId")]
    type_id: i32,
    #[serde(default, alias = "Enabled")]
    enabled: i32,
    #[serde(default, alias = "updatedAt", alias = "UpdatedAt")]
    updated_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivOutageTypeDto {
    #[serde(default, alias = "Name")]
    name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivActiveScheduleDto {
    #[serde(default, alias = "From")]
    from: Option<String>,
    #[serde(default, alias = "To")]
    to: Option<String>,
    #[serde(default, alias = "Series")]
    series: Option<Vec<MykolaivScheduleSeriesDto>>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivScheduleSeriesDto {
    #[serde(default, alias = "timeSeriesId", alias = "TimeSeriesId")]
    time_series_id: i32,
    #[serde(default, alias = "outageQueueId", alias = "OutageQueueId")]
    outage_queue_id: i32,
    #[serde(default, alias = "Type")]
    r#type: Option<String>,
    #[serde(default, alias = "updatedAt", alias = "UpdatedAt")]
    updated_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MykolaivTimeSeriesDto {
    #[serde(default, alias = "Id")]
    id: i32,
    #[serde(default, alias = "Start")]
    start: Option<String>,
    #[serde(default, alias = "End")]
    end: Option<String>,
}

#[derive(Debug, Clone)]
struct MykolaivNsRef {
    ns_id: i32,
}

#[derive(Debug, Clone)]
struct MykolaivStreetRef {
    street_id: i32,
    name: String,
}

#[derive(Debug, Clone)]
struct MykolaivHouseRef {
    dom_id: i32,
    name: String,
}

#[derive(Debug, Clone)]
struct MykolaivOutageBinding {
    outage_id: i32,
    outage_name: String,
    outage_type_id: i32,
    outage_type_name: String,
    enabled: i32,
    updated_at: Option<String>,
}

#[derive(Debug, Clone)]
struct MykolaivActiveProfile {
    checked_at_utc: DateTime<Utc>,
    active_schedules: Vec<MykolaivActiveScheduleDto>,
    queue_by_id: HashMap<i32, MykolaivOutageBinding>,
    active_queue_ids: HashSet<i32>,
    active_type_id: Option<i32>,
    active_type_label: String,
    update_timestamp_utc: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct CachedEntry<T> {
    value: T,
    updated_at_utc: DateTime<Utc>,
    generation: u64,
}

fn insert_bounded_cache<T>(
    map: &mut HashMap<String, CachedEntry<T>>,
    key: String,
    entry: CachedEntry<T>,
    ttl_secs: i64,
    max_entries: usize,
) {
    if map.len() >= max_entries && !map.contains_key(&key) {
        let now = entry.updated_at_utc;
        map.retain(|_, v| (now - v.updated_at_utc).num_seconds() <= ttl_secs);
        while map.len() >= max_entries {
            let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.updated_at_utc)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest_key);
        }
    }
    map.insert(key, entry);
}

/// Snapshot query parameters for [`MykolaivClient::fetch_region_snapshot`].
#[derive(Debug, Clone, Copy)]
pub struct MykolaivSnapshotRequest<'a> {
    pub region_id: &'a str,
    pub source_url: &'a str,
    pub region_affiliation: Option<&'a str>,
    pub include_city: bool,
    pub lookups: &'a [DtekAddressLookupRequest],
    pub fetch_timeout_seconds: i32,
}

/// Address lookup query parameters for [`MykolaivClient::resolve_worker_lookup`]
/// and [`MykolaivClient::resolve_address_group`].
#[derive(Debug, Clone, Copy)]
pub struct MykolaivAddressQuery<'a> {
    pub source_url: &'a str,
    pub include_city: bool,
    pub city: &'a str,
    pub street: &'a str,
    pub house: &'a str,
    pub fetch_timeout_seconds: i32,
}

/// Optional audit metadata returned alongside a Mykolaiv address lookup.
#[derive(Debug, Clone, Default)]
pub struct MykolaivLookupAudit {
    pub resolved_house_key: Option<String>,
    pub filtered_address_lookup_json: Option<String>,
}

/// Resolution pair returned by `MykolaivClient::resolve_worker_lookup`.
#[derive(Debug, Clone)]
pub struct MykolaivWorkerLookup {
    pub result: DtekAddressLookupResult,
    pub audit: MykolaivLookupAudit,
}

#[derive(Default)]
struct MykolaivCaches {
    tomorrow: Option<TomorrowObservation>,
    city_index_by_source: HashMap<String, CachedEntry<HashMap<String, Vec<MykolaivNsRef>>>>,
    street_catalog_by_city: HashMap<String, CachedEntry<Vec<MykolaivStreetRef>>>,
    house_catalog_by_street: HashMap<String, CachedEntry<Vec<MykolaivHouseRef>>>,
    outage_by_dom: HashMap<String, CachedEntry<Vec<MykolaivOutageBinding>>>,
    active_profile_by_source: HashMap<String, CachedEntry<MykolaivActiveProfile>>,
}

/// Native Rust client for the Mykolaivoblenergo REST API (`off.energy.mk.ua`).
///
/// Faithfully ports the Mykolaiv HTTP endpoints & DTEK `DisconSchedule` normalization from
/// `DtekBrowserClient.cs`, `DtekAddressBrowserClient.cs`, and `ScheduleFetcher.cs`:
/// - `/api/addr/filii`
/// - `/api/addr/filii/{id}/ns`
/// - `/api/addr/ns/{id}/street`
/// - `/api/addr/street/{id}/dom`
/// - `/api/addr/dom/{id}/outage-queue`
/// - `/api/outage-queue/by-type/{1,2,3}`
/// - `/api/v2/schedule/active`
/// - `/api/schedule/time-series`
///
/// Routed through `ProviderProxy` (`no_proxy()` + explicit loopback proxy).
#[derive(Clone)]
pub struct MykolaivClient {
    confirm_tomorrow: bool,
    http: reqwest::Client,
    clock: Arc<dyn Clock>,
    coordinator: Option<Arc<DtekRequestCoordinator>>,
    caches: Arc<parking_lot::Mutex<MykolaivCaches>>,
}

impl std::fmt::Debug for MykolaivClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MykolaivClient")
            .field("has_coordinator", &self.coordinator.is_some())
            .finish()
    }
}

impl MykolaivClient {
    /// Creates a production client routed through `ProviderProxy`.
    pub fn create(coordinator: Option<Arc<DtekRequestCoordinator>>) -> Result<Self, anyhow::Error> {
        let http = ProviderProxy::create_reqwest_builder(false)?
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5
                    || attempt.url().scheme() != "https"
                    || !attempt
                        .url()
                        .host_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(MYKOLAIV_HOST))
                {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self::with_http_client(
            http,
            SystemClock::shared(),
            coordinator,
        ))
    }

    fn current_generation(&self, source_url: &str) -> u64 {
        self.coordinator
            .as_ref()
            .and_then(|c| c.get_generation(source_url).ok())
            .unwrap_or(0)
    }

    /// Creates a client using an injected `reqwest::Client`, `Clock`, and optional `DtekRequestCoordinator`.
    pub fn with_http_client(
        http: reqwest::Client,
        clock: Arc<dyn Clock>,
        coordinator: Option<Arc<DtekRequestCoordinator>>,
    ) -> Self {
        Self {
            http,
            clock,
            coordinator,
            confirm_tomorrow: false,
            caches: Arc::new(parking_lot::Mutex::new(MykolaivCaches::default())),
        }
    }

    /// Enable for the long-running notification worker, not one-shot exports.
    #[must_use]
    pub fn with_tomorrow_confirmation(mut self) -> Self {
        self.confirm_tomorrow = true;
        self
    }

    /// Fetches and normalizes the Mykolaiv schedule into DTEK `DisconSchedule` JSON format.
    pub async fn fetch_schedule_json(
        &self,
        region_id: &str,
        source_url: &str,
        region_affiliation: Option<&str>,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<String, CollectorError> {
        let active_profile = self
            .get_active_profile(source_url, fetch_timeout_seconds, cancel)
            .await?;

        let queues: Vec<&MykolaivOutageBinding> = active_profile
            .queue_by_id
            .values()
            .filter(|q| q.outage_type_id == 3)
            .collect();
        if queues.is_empty() {
            return Err(CollectorError::Mykolaiv(
                "Mykolaiv API returned an empty GPV queue list.".to_string(),
            ));
        }

        let mut queue_name_by_id: HashMap<i32, String> = HashMap::new();
        for q in queues {
            let trimmed = q.outage_name.trim();
            if q.outage_id > 0 && !trimmed.is_empty() {
                queue_name_by_id
                    .entry(q.outage_id)
                    .or_insert_with(|| trimmed.to_string());
            }
        }

        let time_series = self
            .get_time_series(source_url, fetch_timeout_seconds, cancel)
            .await?;
        if time_series.is_empty() {
            return Err(CollectorError::Mykolaiv(
                "Mykolaiv API returned an empty time series list.".to_string(),
            ));
        }

        let mut sorted_slots = time_series;
        sorted_slots.sort_by_key(|x| x.id);
        if sorted_slots.iter().any(|slot| slot.id <= 0)
            || sorted_slots.windows(2).any(|pair| pair[0].id == pair[1].id)
        {
            return Err(CollectorError::Mykolaiv(
                "Mykolaiv API time series IDs are invalid.".to_string(),
            ));
        }

        let mut all_group_keys: Vec<String> = Vec::new();
        for name in queue_name_by_id.values() {
            let normalized = normalize_group_key(&format!("GPV{}", name.trim()));
            if !normalized.trim().is_empty()
                && !all_group_keys
                    .iter()
                    .any(|g| ordinal_ignore_case_eq(g, &normalized))
            {
                all_group_keys.push(normalized);
            }
        }
        all_group_keys.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        if all_group_keys.is_empty() {
            return Err(CollectorError::Mykolaiv(
                "Mykolaiv API does not contain valid GPV group names.".to_string(),
            ));
        }

        let mut day_schedules: BTreeMap<i64, BTreeMap<String, BTreeMap<String, &'static str>>> =
            BTreeMap::new();
        let mut update_timestamp_utc: Option<DateTime<Utc>> = None;

        for schedule in &active_profile.active_schedules {
            if cancel.is_cancelled() {
                return Err(CollectorError::Canceled);
            }
            // An empty list means no active schedule. Unreadable rows must never
            // fall through to the empty-list path and fabricate two clear days.
            let from_utc = schedule
                .from
                .as_deref()
                .and_then(parse_mykolaiv_timestamp)
                .ok_or_else(|| CollectorError::Mykolaiv("Invalid schedule start.".into()))?;
            let day_epoch = to_kyiv_day_epoch(from_utc);
            if day_epoch <= 0
                || schedule.to.as_deref().is_some_and(|to| {
                    parse_mykolaiv_timestamp(to).is_none_or(|end| end <= from_utc)
                })
            {
                return Err(CollectorError::Mykolaiv("Invalid schedule dates.".into()));
            }

            let day_by_group = day_schedules.entry(day_epoch).or_default();

            if let Some(series_list) = &schedule.series {
                for series in series_list {
                    let Some(queue_name) = queue_name_by_id.get(&series.outage_queue_id) else {
                        if active_profile
                            .queue_by_id
                            .get(&series.outage_queue_id)
                            .is_some_and(|queue| matches!(queue.outage_type_id, 1 | 2))
                        {
                            continue;
                        }
                        return Err(CollectorError::Mykolaiv("Unknown schedule queue.".into()));
                    };
                    if sorted_slots
                        .binary_search_by_key(&series.time_series_id, |slot| slot.id)
                        .is_err()
                    {
                        return Err(CollectorError::Mykolaiv("Unknown schedule slot.".into()));
                    }
                    let group_key = normalize_group_key(&format!("GPV{}", queue_name.trim()));
                    // Leave gaps unset until all rows arrive. An explicit ENABLE must
                    // override POSSIBLE_OUTAGE, while a missing row must not.
                    let slot_states = day_by_group.entry(group_key).or_default();
                    let slot_key = series.time_series_id.to_string();
                    let next_state = map_series_state(series.r#type.as_deref());
                    if slot_states
                        .get(&slot_key)
                        .is_none_or(|current| state_priority(next_state) >= state_priority(current))
                    {
                        slot_states.insert(slot_key, next_state);
                    }

                    if let Some(updated) = series
                        .updated_at
                        .as_deref()
                        .and_then(parse_mykolaiv_timestamp)
                    {
                        if update_timestamp_utc.is_none_or(|prev| updated > prev) {
                            update_timestamp_utc = Some(updated);
                        }
                    }
                }
            } else {
                return Err(CollectorError::Mykolaiv("Missing schedule series.".into()));
            }
        }

        let now_utc = self.clock.now_utc();
        if active_profile.active_schedules.is_empty() {
            let today_date = utc_to_local_date(active_profile.checked_at_utc, KYIV_TZ);
            let now_epoch = local_day_epoch(today_date, KYIV_TZ);
            let tomorrow_epoch = local_day_epoch(today_date + chrono::Duration::days(1), KYIV_TZ);
            if now_epoch > 0 && tomorrow_epoch > now_epoch {
                let mut empty_today = BTreeMap::new();
                let mut empty_tomorrow = BTreeMap::new();
                for group_key in &all_group_keys {
                    empty_today.insert(group_key.clone(), init_slot_states(&sorted_slots));
                    empty_tomorrow.insert(group_key.clone(), init_slot_states(&sorted_slots));
                }
                day_schedules.insert(now_epoch, empty_today);
                day_schedules.insert(tomorrow_epoch, empty_tomorrow);
            }
        }

        for day_by_group in day_schedules.values_mut() {
            if day_by_group.is_empty() {
                return Err(CollectorError::Mykolaiv(
                    "No hourly schedule for the active outage type.".into(),
                ));
            }
            for group_key in &all_group_keys {
                let slot_states = day_by_group
                    .entry(group_key.clone())
                    .or_insert_with(|| init_slot_states(&sorted_slots));
                for slot in &sorted_slots {
                    slot_states.entry(slot.id.to_string()).or_insert("yes");
                }
            }
        }

        let mut withdrawn = None;
        if self.confirm_tomorrow {
            let checked = active_profile.checked_at_utc;
            let date = utc_to_local_date(checked, KYIV_TZ);
            let tomorrow = local_day_epoch(date + chrono::Duration::days(1), KYIV_TZ);
            // Empty API arrays produce synthetic clear days for legacy consumers.
            // They are not a publication of tomorrow's schedule.
            let present = !active_profile.active_schedules.is_empty()
                && day_schedules.contains_key(&tomorrow);
            if utc_to_local_date(now_utc, KYIV_TZ) != date {
                return Err(CollectorError::Mykolaiv(
                    "Schedule crossed local midnight.".into(),
                ));
            }
            let verdict = TomorrowObservation::observe(
                &mut self.caches.lock().tomorrow,
                tomorrow,
                present,
                checked,
            );
            if verdict != Some(true) {
                day_schedules.remove(&tomorrow);
            }
            if verdict == Some(false) {
                withdrawn = Some(tomorrow);
            }
        }
        let day_epochs: Vec<i64> = day_schedules.keys().copied().collect();
        let today_epoch = resolve_today_epoch(&day_epochs, now_utc)
            .or_else(|| day_epochs.first().copied())
            .unwrap_or(0);

        let mut fact_data = Map::new();
        for (epoch, day_map) in day_schedules {
            let mut groups_obj = Map::new();
            for (group_key, slots) in day_map {
                let mut slots_obj = Map::new();
                for (slot_id, state) in slots {
                    let token = if state == "possible_outage" {
                        "maybe"
                    } else {
                        state
                    };
                    slots_obj.insert(slot_id, Value::String(token.to_string()));
                }
                groups_obj.insert(group_key, Value::Object(slots_obj));
            }
            fact_data.insert(epoch.to_string(), Value::Object(groups_obj));
        }

        let mut sch_names = Map::new();
        for key in &all_group_keys {
            sch_names.insert(key.clone(), Value::String(build_group_label(key)));
        }

        let mut time_zone_slots = Map::new();
        for slot in &sorted_slots {
            let start = normalize_time_label(slot.start.as_deref())?;
            let end = normalize_time_label(slot.end.as_deref())?;
            let range = format!("{start}-{end}");
            time_zone_slots.insert(slot.id.to_string(), json!([range, start, end]));
        }

        let update_text = update_timestamp_utc
            .or(active_profile.update_timestamp_utc)
            .map(|dt| {
                dt.with_timezone(&KYIV_TZ)
                    .format("%d.%m.%Y %H:%M")
                    .to_string()
            });
        let active_updated_text = active_profile.update_timestamp_utc.map(|dt| {
            dt.with_timezone(&KYIV_TZ)
                .format("%d.%m.%Y %H:%M")
                .to_string()
        });
        let affiliation = region_affiliation
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let type_mismatch = active_profile.active_type_id.is_some_and(|id| id != 3);

        let mut payload = json!({
            "regionId": region_id,
            "regionAffiliation": affiliation,
            "updateTimestamp": update_text,
            "checkedAt": active_profile.checked_at_utc.to_rfc3339(),
            "activeOutageTypeId": active_profile.active_type_id,
            "activeOutageType": active_profile.active_type_label,
            "activeOutageUpdatedAt": active_updated_text,
            "activeOutageTypeMismatch": type_mismatch,
            "activeOutageGpvFallback": false,
            "fact": {
                "today": today_epoch,
                "update": update_text,
                "data": Value::Object(fact_data)
            },
            "preset": {
                "sch_names": Value::Object(sch_names),
                "time_zone": Value::Object(time_zone_slots),
                "time_type": {
                    "yes": "Світло є",
                    "no": "Світла немає",
                    "maybe": "Можливе відключення"
                },
                "days_mini": {
                    "1": "Пн", "2": "Вт", "3": "Ср", "4": "Чт", "5": "Пт", "6": "Сб", "7": "Нд"
                },
                "days": {
                    "1": "Понеділок",
                    "2": "Вівторок",
                    "3": "Середа",
                    "4": "Четвер",
                    "5": "П'ятниця",
                    "6": "Субота",
                    "7": "Неділя"
                }
            }
        });

        if let Some(day) = withdrawn {
            payload["mykolaivWithdrawnDay"] = json!(day);
        }
        serde_json::to_string(&payload).map_err(|e| {
            CollectorError::Mykolaiv(format!("Failed to serialize schedule JSON: {e}"))
        })
    }

    /// Fetches a full worker `DtekRegionSnapshot` (normalized schedule JSON + address resolutions).
    pub async fn fetch_region_snapshot(
        &self,
        request: MykolaivSnapshotRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<DtekRegionSnapshot, CollectorError> {
        let schedule_json = match self
            .fetch_schedule_json(
                request.region_id,
                request.source_url,
                request.region_affiliation,
                request.fetch_timeout_seconds,
                cancel,
            )
            .await
        {
            Ok(json) => json,
            Err(CollectorError::Canceled) => return Err(CollectorError::Canceled),
            Err(CollectorError::SourceUnavailable(e)) => {
                return Err(CollectorError::SourceUnavailable(e));
            }
            Err(err) => return Ok(DtekRegionSnapshot::failed(err.to_string())),
        };

        let mut address_results: HashMap<String, DtekAddressLookupResult> = HashMap::new();
        if request.lookups.is_empty() {
            return Ok(DtekRegionSnapshot::ok(
                schedule_json,
                address_results,
                None,
                None,
            ));
        }

        let mut result_by_address: HashMap<String, DtekAddressLookupResult> = HashMap::new();
        for lookup in request.lookups {
            if cancel.is_cancelled() {
                return Err(CollectorError::Canceled);
            }
            let addr_key = build_address_lookup_cache_key(lookup, request.include_city);
            let resolved = if let Some(cached) = result_by_address.get(&addr_key) {
                cached.clone()
            } else {
                let res = self
                    .resolve_worker_lookup(
                        MykolaivAddressQuery {
                            source_url: request.source_url,
                            include_city: request.include_city,
                            city: &lookup.city,
                            street: &lookup.street,
                            house: &lookup.house,
                            fetch_timeout_seconds: request.fetch_timeout_seconds,
                        },
                        cancel,
                    )
                    .await?;
                result_by_address.insert(addr_key, res.result.clone());
                res.result
            };
            address_results.insert(lookup.subscription_key.clone(), resolved);
        }

        Ok(DtekRegionSnapshot::ok(
            schedule_json,
            address_results,
            None,
            None,
        ))
    }

    /// Resolves a single address lookup with full worker outage info + audit payload.
    pub async fn resolve_worker_lookup(
        &self,
        query: MykolaivAddressQuery<'_>,
        cancel: &CancellationToken,
    ) -> Result<MykolaivWorkerLookup, CollectorError> {
        let MykolaivAddressQuery {
            source_url,
            include_city,
            city,
            street,
            house,
            fetch_timeout_seconds,
        } = query;
        if street.trim().is_empty() || house.trim().is_empty() {
            return Ok(failed_worker_lookup("Street or house is empty."));
        }
        if include_city && city.trim().is_empty() {
            return Ok(failed_worker_lookup(
                "City is required for selected region.",
            ));
        }

        let houses = self
            .get_house_entries_by_city_street(
                source_url,
                city,
                street,
                fetch_timeout_seconds,
                cancel,
            )
            .await?;
        if houses.is_empty() {
            return Ok(failed_worker_lookup(
                "Requested street is missing in Mykolaiv API response.",
            ));
        }

        let Some((mut resolved_entries, resolved_house_name)) =
            resolve_house_entries(&houses, house)
        else {
            return Ok(failed_worker_lookup(
                "Requested house is missing in Mykolaiv API response.",
            ));
        };
        resolved_entries.sort_by_key(|x| x.dom_id);

        let active_profile = self
            .get_active_profile(source_url, fetch_timeout_seconds, cancel)
            .await?;

        let mut selected_group_queue: Option<MykolaivOutageBinding> = None;
        let mut selected_outage_queue: Option<MykolaivOutageBinding> = None;
        let mut fallback_group_queue: Option<MykolaivOutageBinding> = None;
        let mut selected_dom_id: i32 = 0;
        let mut selected_rank: i32 = -1;

        for dom in &resolved_entries {
            if cancel.is_cancelled() {
                return Err(CollectorError::Canceled);
            }
            let queues = self
                .get_outage_queues_for_dom(source_url, dom.dom_id, fetch_timeout_seconds, cancel)
                .await?;

            let gpv_queue = queues
                .iter()
                .filter(|x| x.outage_type_id == 3 && !x.outage_name.trim().is_empty())
                .min_by(|a, b| {
                    let ka = normalize_group_key(&format!("GPV{}", a.outage_name));
                    let kb = normalize_group_key(&format!("GPV{}", b.outage_name));
                    ordinal_ignore_case_cmp(&ka, &kb)
                })
                .cloned();

            if fallback_group_queue.is_none() {
                fallback_group_queue = gpv_queue.clone();
            }

            let active_queue = queues
                .iter()
                .filter(|x| {
                    !x.outage_name.trim().is_empty()
                        && active_profile.active_queue_ids.contains(&x.outage_id)
                })
                .min_by(|a, b| {
                    outage_type_priority(a.outage_type_id)
                        .cmp(&outage_type_priority(b.outage_type_id))
                        .then_with(|| {
                            ordinal_ignore_case_cmp(
                                &normalize_lookup_part(&a.outage_name),
                                &normalize_lookup_part(&b.outage_name),
                            )
                        })
                })
                .cloned();

            let active_type_queue = active_profile.active_type_id.and_then(|active_type| {
                queues
                    .iter()
                    .filter(|x| !x.outage_name.trim().is_empty() && x.outage_type_id == active_type)
                    .min_by(|a, b| {
                        ordinal_ignore_case_cmp(
                            &normalize_lookup_part(&a.outage_name),
                            &normalize_lookup_part(&b.outage_name),
                        )
                    })
                    .cloned()
            });

            let info_queue = active_queue
                .clone()
                .or_else(|| active_type_queue.clone())
                .or_else(|| gpv_queue.clone())
                .or_else(|| {
                    queues
                        .iter()
                        .filter(|x| !x.outage_name.trim().is_empty())
                        .min_by(|a, b| {
                            outage_type_priority(a.outage_type_id)
                                .cmp(&outage_type_priority(b.outage_type_id))
                                .then_with(|| {
                                    ordinal_ignore_case_cmp(
                                        &normalize_lookup_part(&a.outage_name),
                                        &normalize_lookup_part(&b.outage_name),
                                    )
                                })
                        })
                        .cloned()
                });

            if info_queue.is_none() && gpv_queue.is_none() {
                continue;
            }

            let rank = if active_queue.is_some() {
                4
            } else if active_type_queue.is_some() {
                3
            } else if gpv_queue.is_some() {
                2
            } else {
                1
            };

            if rank > selected_rank
                || (rank == selected_rank && (selected_dom_id <= 0 || dom.dom_id < selected_dom_id))
            {
                selected_rank = rank;
                selected_dom_id = dom.dom_id;
                selected_group_queue = gpv_queue.clone();
                selected_outage_queue = info_queue.or(gpv_queue);
            }
        }

        let selected_group_queue = match selected_group_queue.or(fallback_group_queue) {
            Some(q) => q,
            None => {
                return Ok(failed_worker_lookup(
                    "Unable to determine GPV group for this address.",
                ));
            }
        };
        let selected_outage_queue =
            selected_outage_queue.unwrap_or_else(|| selected_group_queue.clone());

        let group_key = normalize_group_key(&format!("GPV{}", selected_group_queue.outage_name));
        let group_label = build_group_label(&group_key);
        let outage_type_label = if !selected_outage_queue.outage_type_name.trim().is_empty() {
            selected_outage_queue.outage_type_name.trim().to_string()
        } else {
            resolve_outage_type_label(Some(selected_outage_queue.outage_type_id))
        };
        let outage_name = selected_outage_queue.outage_name.trim();
        let is_current_queue = active_profile
            .active_queue_ids
            .contains(&selected_outage_queue.outage_id);

        let mut outage_info = String::new();
        if !outage_name.is_empty() {
            if is_current_queue {
                outage_info = format!("Діє зараз: {outage_type_label} {outage_name}");
            } else if active_profile.active_type_id == Some(selected_outage_queue.outage_type_id) {
                outage_info = format!("Активний графік: {outage_type_label} {outage_name}");
            } else {
                outage_info = format!("{outage_type_label} {outage_name}");
            }
        }

        if selected_outage_queue.outage_type_id != 3 {
            let gpv_name = selected_group_queue.outage_name.trim();
            if !gpv_name.is_empty() {
                if outage_info.is_empty() {
                    outage_info = format!("ГПВ {gpv_name}");
                } else {
                    outage_info = format!("{outage_info}. ГПВ {gpv_name}");
                }
            }
        }

        if active_profile.active_type_id.is_some_and(|id| id != 3) {
            if outage_info.is_empty() {
                outage_info = format!("Активний режим: {}", active_profile.active_type_label);
            } else {
                outage_info = format!(
                    "{outage_info}. Активний режим: {}",
                    active_profile.active_type_label
                );
            }
        }

        let outage_update_timestamp = selected_outage_queue
            .updated_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                active_profile
                    .update_timestamp_utc
                    .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            });

        let result = DtekAddressLookupResult {
            success: true,
            group_key: Some(group_key),
            group_label: Some(group_label),
            outage_info: (!outage_info.trim().is_empty()).then_some(outage_info),
            outage_sub_type: Some(outage_type_label),
            outage_start_date: None,
            outage_end_date: None,
            outage_update_timestamp,
            ..DtekAddressLookupResult::default()
        };

        let mut sorted_active_ids: Vec<i32> =
            active_profile.active_queue_ids.iter().copied().collect();
        sorted_active_ids.sort_unstable();

        let audit_json = serde_json::to_string(&json!({
            "city": city.trim(),
            "street": street.trim(),
            "requestedHouse": house.trim(),
            "resolvedHouse": resolved_house_name,
            "selectedDomId": selected_dom_id,
            "selectedGroupQueue": {
                "OutageId": selected_group_queue.outage_id,
                "OutageName": selected_group_queue.outage_name,
                "OutageTypeId": selected_group_queue.outage_type_id,
                "OutageTypeName": selected_group_queue.outage_type_name,
                "Enabled": selected_group_queue.enabled,
                "UpdatedAt": selected_group_queue.updated_at
            },
            "selectedOutageQueue": {
                "OutageId": selected_outage_queue.outage_id,
                "OutageName": selected_outage_queue.outage_name,
                "OutageTypeId": selected_outage_queue.outage_type_id,
                "OutageTypeName": selected_outage_queue.outage_type_name,
                "Enabled": selected_outage_queue.enabled,
                "UpdatedAt": selected_outage_queue.updated_at
            },
            "activeTypeId": active_profile.active_type_id,
            "activeTypeLabel": active_profile.active_type_label,
            "activeQueueIds": sorted_active_ids
        }))
        .ok();

        Ok(MykolaivWorkerLookup {
            result,
            audit: MykolaivLookupAudit {
                resolved_house_key: Some(resolved_house_name),
                filtered_address_lookup_json: audit_json,
            },
        })
    }

    pub async fn fetch_city_candidates(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError> {
        let index = self
            .get_city_index(source_url, fetch_timeout_seconds, cancel)
            .await?;
        Ok(ValueCandidatesResult::ok(index.into_keys()))
    }

    pub async fn fetch_street_candidates(
        &self,
        source_url: &str,
        include_city: bool,
        city: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<ValueCandidatesResult, CollectorError> {
        if include_city {
            if city.trim().is_empty() {
                return Ok(ValueCandidatesResult::failed(
                    "City is required for selected region.",
                ));
            }
            let streets = self
                .get_street_entries_by_city(source_url, city, fetch_timeout_seconds, cancel)
                .await?;
            return Ok(ValueCandidatesResult::ok(
                streets.into_iter().map(|s| s.name),
            ));
        }

        let index = self
            .get_city_index(source_url, fetch_timeout_seconds, cancel)
            .await?;
        let mut all_streets = Vec::new();
        for city_name in index.keys() {
            if cancel.is_cancelled() {
                return Err(CollectorError::Canceled);
            }
            let streets = self
                .get_street_entries_by_city(source_url, city_name, fetch_timeout_seconds, cancel)
                .await?;
            all_streets.extend(streets.into_iter().map(|s| s.name));
        }
        Ok(ValueCandidatesResult::ok(all_streets))
    }

    pub async fn fetch_street_catalog(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<StreetCatalogResult, CollectorError> {
        let cities = self
            .fetch_city_candidates(source_url, fetch_timeout_seconds, cancel)
            .await?;
        if !cities.success {
            return Ok(StreetCatalogResult::failed(
                cities
                    .error
                    .unwrap_or_else(|| "City catalog is unavailable.".to_string()),
            ));
        }
        let mut streets_by_city = HashMap::new();
        for city in cities.values {
            if cancel.is_cancelled() {
                return Err(CollectorError::Canceled);
            }
            let streets = self
                .fetch_street_candidates(source_url, true, &city, fetch_timeout_seconds, cancel)
                .await?;
            if !streets.success {
                return Ok(StreetCatalogResult::failed(
                    streets
                        .error
                        .unwrap_or_else(|| "Street catalog is unavailable.".to_string()),
                ));
            }
            streets_by_city.insert(city, streets.values);
        }
        Ok(StreetCatalogResult::ok(streets_by_city))
    }

    pub async fn fetch_house_candidates(
        &self,
        source_url: &str,
        include_city: bool,
        city: &str,
        street: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<HouseCandidatesResult, CollectorError> {
        if include_city && city.trim().is_empty() {
            return Ok(HouseCandidatesResult::failed(
                "City is required for selected region.",
            ));
        }
        let houses = self
            .get_house_entries_by_city_street(
                source_url,
                city,
                street,
                fetch_timeout_seconds,
                cancel,
            )
            .await?;
        Ok(HouseCandidatesResult::ok(
            houses.into_iter().map(|h| h.name),
        ))
    }

    pub async fn fetch_group_candidates(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<GroupCandidatesResult, CollectorError> {
        let queues = self
            .get_queues_by_type(source_url, 3, fetch_timeout_seconds, cancel)
            .await?;
        let mut groups: Vec<String> = Vec::new();
        for q in queues {
            if q.outage_name.trim().is_empty() {
                continue;
            }
            let normalized = normalize_group_key(&format!("GPV{}", q.outage_name));
            if !normalized.trim().is_empty()
                && !groups
                    .iter()
                    .any(|g| ordinal_ignore_case_eq(g, &normalized))
            {
                groups.push(normalized);
            }
        }
        groups.sort_by(|a, b| compare_outage_groups(a, b));
        Ok(GroupCandidatesResult::ok(groups))
    }

    pub async fn resolve_address_group(
        &self,
        query: MykolaivAddressQuery<'_>,
        cancel: &CancellationToken,
    ) -> Result<AddressGroupResolutionResult, CollectorError> {
        let MykolaivAddressQuery {
            source_url,
            include_city,
            city,
            street,
            house,
            fetch_timeout_seconds,
        } = query;
        if include_city && city.trim().is_empty() {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                "City is required for selected region.",
            )));
        }
        let houses = self
            .get_house_entries_by_city_street(
                source_url,
                city,
                street,
                fetch_timeout_seconds,
                cancel,
            )
            .await?;
        if houses.is_empty() {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                "Requested street is missing in Mykolaiv API response.",
            )));
        }
        let Some((mut resolved_entries, _)) = resolve_house_entries(&houses, house) else {
            return Ok(AddressGroupResolutionResult::not_resolved(Some(
                "Requested house is missing in Mykolaiv API response.",
            )));
        };
        resolved_entries.sort_by_key(|x| x.dom_id);

        for dom in resolved_entries {
            if cancel.is_cancelled() {
                return Err(CollectorError::Canceled);
            }
            let queues = self
                .get_outage_queues_for_dom(source_url, dom.dom_id, fetch_timeout_seconds, cancel)
                .await?;
            let gpv = queues
                .into_iter()
                .filter(|x| x.outage_type_id == 3 && !x.outage_name.trim().is_empty())
                .min_by(|a, b| {
                    let ka = normalize_group_key(&format!("GPV{}", a.outage_name));
                    let kb = normalize_group_key(&format!("GPV{}", b.outage_name));
                    ordinal_ignore_case_cmp(&ka, &kb)
                });
            if let Some(binding) = gpv {
                let normalized = normalize_group_key(&format!("GPV{}", binding.outage_name));
                let label = build_group_label(&normalized);
                return Ok(AddressGroupResolutionResult::found(normalized, label, None));
            }
        }

        Ok(AddressGroupResolutionResult::not_resolved(Some(
            "Unable to determine GPV group for this address.",
        )))
    }

    /// Converts worker catalog results cleanly for `ScheduleCollector`.
    pub async fn fetch_worker_city_candidates(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError> {
        let res = self
            .fetch_city_candidates(source_url, fetch_timeout_seconds, cancel)
            .await?;
        Ok(DtekValueCandidatesResult {
            success: res.success,
            error: res.error,
            values: res.values,
        })
    }

    pub async fn fetch_worker_street_candidates(
        &self,
        source_url: &str,
        include_city: bool,
        city: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<DtekValueCandidatesResult, CollectorError> {
        let res = self
            .fetch_street_candidates(
                source_url,
                include_city,
                city,
                fetch_timeout_seconds,
                cancel,
            )
            .await?;
        Ok(DtekValueCandidatesResult {
            success: res.success,
            error: res.error,
            values: res.values,
        })
    }

    pub async fn fetch_worker_house_candidates(
        &self,
        source_url: &str,
        include_city: bool,
        city: &str,
        street: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<DtekHouseCandidatesResult, CollectorError> {
        let res = self
            .fetch_house_candidates(
                source_url,
                include_city,
                city,
                street,
                fetch_timeout_seconds,
                cancel,
            )
            .await?;
        Ok(DtekHouseCandidatesResult {
            success: res.success,
            error: res.error,
            houses: res.houses,
        })
    }

    pub async fn fetch_worker_street_catalog(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<DtekStreetCatalogResult, CollectorError> {
        let res = self
            .fetch_street_catalog(source_url, fetch_timeout_seconds, cancel)
            .await?;
        Ok(DtekStreetCatalogResult {
            success: res.success,
            error: res.error,
            streets_by_city: res.streets_by_city,
        })
    }

    async fn get_city_index(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<HashMap<String, Vec<MykolaivNsRef>>, CollectorError> {
        let source_key = build_source_key(source_url);
        let gen = self.current_generation(source_url);
        let now = self.clock.now_utc();
        {
            let mut guard = self.caches.lock();
            if let Some(entry) = guard.city_index_by_source.get(&source_key) {
                if entry.generation == gen
                    && (now - entry.updated_at_utc).num_seconds() <= ADDRESS_CACHE_TTL_SECS
                {
                    return Ok(entry.value.clone());
                }
                guard.city_index_by_source.remove(&source_key);
            }
        }

        let filii: Vec<MykolaivFiliyaDto> = self
            .get_json(source_url, "/api/addr/filii", fetch_timeout_seconds, cancel)
            .await?;
        if filii.is_empty() {
            return Ok(HashMap::new());
        }

        let mut ns_futures = Vec::new();
        for f in filii.into_iter().filter(|x| x.idfilial > 0) {
            let path = format!("/api/addr/filii/{}/ns", f.idfilial);
            ns_futures.push(self.get_json::<Vec<MykolaivNsDto>>(
                source_url,
                path,
                fetch_timeout_seconds,
                cancel,
            ));
        }
        let ns_batches = futures_util::future::try_join_all(ns_futures).await?;

        let mut by_city: HashMap<String, Vec<MykolaivNsRef>> = HashMap::new();
        for batch in ns_batches {
            for item in batch {
                let Some(city_name) = item
                    .naznaspunkt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if item.idnaspunkt <= 0 {
                    continue;
                }
                let existing_key = by_city
                    .keys()
                    .find(|k| ordinal_ignore_case_eq(k, city_name))
                    .cloned();
                let key = existing_key.unwrap_or_else(|| city_name.to_string());
                let items = by_city.entry(key.clone()).or_default();
                if !items.iter().any(|x| x.ns_id == item.idnaspunkt) {
                    items.push(MykolaivNsRef {
                        ns_id: item.idnaspunkt,
                    });
                }
            }
        }

        let gen_after = self.current_generation(source_url);
        let mut guard = self.caches.lock();
        insert_bounded_cache(
            &mut guard.city_index_by_source,
            source_key,
            CachedEntry {
                value: by_city.clone(),
                updated_at_utc: self.clock.now_utc(),
                generation: gen_after,
            },
            ADDRESS_CACHE_TTL_SECS,
            MAX_SOURCE_CACHE_ENTRIES,
        );
        Ok(by_city)
    }

    async fn get_street_entries_by_city(
        &self,
        source_url: &str,
        city: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<Vec<MykolaivStreetRef>, CollectorError> {
        let city_index = self
            .get_city_index(source_url, fetch_timeout_seconds, cancel)
            .await?;
        let Some(resolved_city) = resolve_city_name(city_index.keys().map(String::as_str), city)
        else {
            return Ok(Vec::new());
        };
        let Some(ns_list) = city_index.get(&resolved_city) else {
            return Ok(Vec::new());
        };
        if ns_list.is_empty() {
            return Ok(Vec::new());
        }

        let cache_key = format!(
            "{}|{}",
            build_source_key(source_url),
            normalize_lookup_part(&resolved_city)
        );
        let gen = self.current_generation(source_url);
        let now = self.clock.now_utc();
        {
            let mut guard = self.caches.lock();
            if let Some(entry) = guard.street_catalog_by_city.get(&cache_key) {
                if entry.generation == gen
                    && (now - entry.updated_at_utc).num_seconds() <= ADDRESS_CACHE_TTL_SECS
                {
                    return Ok(entry.value.clone());
                }
                guard.street_catalog_by_city.remove(&cache_key);
            }
        }

        let mut street_futures = Vec::new();
        for ns in ns_list.iter().filter(|x| x.ns_id > 0) {
            let path = format!("/api/addr/ns/{}/street", ns.ns_id);
            street_futures.push(self.get_json::<Vec<MykolaivStreetDto>>(
                source_url,
                path,
                fetch_timeout_seconds,
                cancel,
            ));
        }
        let batches = futures_util::future::try_join_all(street_futures).await?;

        let mut seen_ids: HashSet<i32> = HashSet::new();
        let mut streets: Vec<MykolaivStreetRef> = Vec::new();
        for batch in batches {
            for item in batch {
                let Some(name) = item
                    .nazstreet
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if item.idstreet > 0 && seen_ids.insert(item.idstreet) {
                    streets.push(MykolaivStreetRef {
                        street_id: item.idstreet,
                        name: name.to_string(),
                    });
                }
            }
        }
        streets.sort_by(|a, b| ordinal_ignore_case_cmp(&a.name, &b.name));

        let gen_after = self.current_generation(source_url);
        let mut guard = self.caches.lock();
        insert_bounded_cache(
            &mut guard.street_catalog_by_city,
            cache_key,
            CachedEntry {
                value: streets.clone(),
                updated_at_utc: self.clock.now_utc(),
                generation: gen_after,
            },
            ADDRESS_CACHE_TTL_SECS,
            MAX_STREET_CACHE_ENTRIES,
        );
        Ok(streets)
    }

    async fn get_house_entries_by_city_street(
        &self,
        source_url: &str,
        city: &str,
        street: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<Vec<MykolaivHouseRef>, CollectorError> {
        if street.trim().is_empty() {
            return Ok(Vec::new());
        }

        let streets = self
            .get_street_entries_by_city(source_url, city, fetch_timeout_seconds, cancel)
            .await?;
        if streets.is_empty() {
            return Ok(Vec::new());
        }

        let street_trimmed = street.trim();
        let normalized_street = normalize_lookup_part(street);
        let mut matched_ids: Vec<i32> = Vec::new();
        for s in streets {
            if (ordinal_ignore_case_eq(&s.name, street_trimmed)
                || normalize_lookup_part(&s.name) == normalized_street)
                && !matched_ids.contains(&s.street_id)
            {
                matched_ids.push(s.street_id);
            }
        }
        if matched_ids.is_empty() {
            return Ok(Vec::new());
        }

        let cache_key = format!(
            "{}|{}|{}",
            build_source_key(source_url),
            normalize_lookup_part(city),
            normalized_street
        );
        let gen = self.current_generation(source_url);
        let now = self.clock.now_utc();
        {
            let mut guard = self.caches.lock();
            if let Some(entry) = guard.house_catalog_by_street.get(&cache_key) {
                if entry.generation == gen
                    && (now - entry.updated_at_utc).num_seconds() <= ADDRESS_CACHE_TTL_SECS
                {
                    return Ok(entry.value.clone());
                }
                guard.house_catalog_by_street.remove(&cache_key);
            }
        }

        let mut house_futures = Vec::new();
        for street_id in matched_ids {
            let path = format!("/api/addr/street/{street_id}/dom");
            house_futures.push(self.get_json::<Vec<MykolaivHouseDto>>(
                source_url,
                path,
                fetch_timeout_seconds,
                cancel,
            ));
        }
        let batches = futures_util::future::try_join_all(house_futures).await?;

        let mut seen_ids: HashSet<i32> = HashSet::new();
        let mut houses: Vec<MykolaivHouseRef> = Vec::new();
        for batch in batches {
            for item in batch {
                let Some(name) = item
                    .nazdom
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if item.iddom > 0 && seen_ids.insert(item.iddom) {
                    houses.push(MykolaivHouseRef {
                        dom_id: item.iddom,
                        name: name.to_string(),
                    });
                }
            }
        }
        houses.sort_by(|a, b| compare_house_numbers(&a.name, &b.name));

        let gen_after = self.current_generation(source_url);
        let mut guard = self.caches.lock();
        insert_bounded_cache(
            &mut guard.house_catalog_by_street,
            cache_key,
            CachedEntry {
                value: houses.clone(),
                updated_at_utc: self.clock.now_utc(),
                generation: gen_after,
            },
            ADDRESS_CACHE_TTL_SECS,
            MAX_HOUSE_CACHE_ENTRIES,
        );
        Ok(houses)
    }

    async fn get_outage_queues_for_dom(
        &self,
        source_url: &str,
        dom_id: i32,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<Vec<MykolaivOutageBinding>, CollectorError> {
        let cache_key = format!("{}|{}", build_source_key(source_url), dom_id);
        let gen = self.current_generation(source_url);
        let now = self.clock.now_utc();
        {
            let mut guard = self.caches.lock();
            if let Some(entry) = guard.outage_by_dom.get(&cache_key) {
                if entry.generation == gen
                    && (now - entry.updated_at_utc).num_seconds() <= OUTAGE_CACHE_TTL_SECS
                {
                    return Ok(entry.value.clone());
                }
                guard.outage_by_dom.remove(&cache_key);
            }
        }

        let path = format!("/api/addr/dom/{dom_id}/outage-queue");
        let raw: Vec<MykolaivOutageQueueBindingDto> = self
            .get_json(source_url, path, fetch_timeout_seconds, cancel)
            .await?;

        let queues: Vec<MykolaivOutageBinding> = raw
            .into_iter()
            .filter_map(|item| {
                let outage = item.outage?;
                Some(MykolaivOutageBinding {
                    outage_id: outage.id,
                    outage_name: outage.name.unwrap_or_default().trim().to_string(),
                    outage_type_id: outage.type_id,
                    outage_type_name: item
                        .outage_type
                        .and_then(|t| t.name)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                    enabled: outage.enabled,
                    updated_at: outage.updated_at.map(|s| s.trim().to_string()),
                })
            })
            .collect();

        let gen_after = self.current_generation(source_url);
        let mut guard = self.caches.lock();
        insert_bounded_cache(
            &mut guard.outage_by_dom,
            cache_key,
            CachedEntry {
                value: queues.clone(),
                updated_at_utc: self.clock.now_utc(),
                generation: gen_after,
            },
            OUTAGE_CACHE_TTL_SECS,
            MAX_DOM_OUTAGE_CACHE_ENTRIES,
        );
        Ok(queues)
    }

    async fn get_queues_by_type(
        &self,
        source_url: &str,
        type_id: i32,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<Vec<MykolaivOutageBinding>, CollectorError> {
        let path = format!("/api/outage-queue/by-type/{type_id}");
        let raw: Vec<MykolaivOutageQueueDto> = self
            .get_json(source_url, path, fetch_timeout_seconds, cancel)
            .await?;

        Ok(raw
            .into_iter()
            .filter(|x| x.id > 0)
            .map(|x| MykolaivOutageBinding {
                outage_id: x.id,
                outage_name: x.name.unwrap_or_default().trim().to_string(),
                outage_type_id: x.type_id,
                outage_type_name: resolve_outage_type_label(Some(type_id)),
                enabled: x.enabled,
                updated_at: x.updated_at.map(|s| s.trim().to_string()),
            })
            .collect())
    }

    async fn get_time_series(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<Vec<MykolaivTimeSeriesDto>, CollectorError> {
        self.get_json(
            source_url,
            "/api/schedule/time-series",
            fetch_timeout_seconds,
            cancel,
        )
        .await
    }

    async fn get_active_schedules(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<Vec<MykolaivActiveScheduleDto>, CollectorError> {
        self.get_json(
            source_url,
            "/api/v2/schedule/active",
            fetch_timeout_seconds,
            cancel,
        )
        .await
    }

    async fn get_active_profile(
        &self,
        source_url: &str,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<MykolaivActiveProfile, CollectorError> {
        let source_key = build_source_key(source_url);
        let gen = self.current_generation(source_url);
        let now = self.clock.now_utc();
        {
            let mut guard = self.caches.lock();
            if let Some(entry) = guard.active_profile_by_source.get(&source_key) {
                if entry.generation == gen
                    && utc_to_local_date(entry.value.checked_at_utc, KYIV_TZ)
                        == utc_to_local_date(now, KYIV_TZ)
                    && now >= entry.updated_at_utc
                    && (now - entry.updated_at_utc).num_seconds() <= OUTAGE_CACHE_TTL_SECS
                    && (!self.confirm_tomorrow
                        || (now - entry.value.checked_at_utc).num_seconds() < MYKOLAIV_CONFIRM_SECS)
                {
                    return Ok(entry.value.clone());
                }
                guard.active_profile_by_source.remove(&source_key);
            }
        }

        let (t1, t2, t3, active_schedules) = tokio::try_join!(
            self.get_queues_by_type(source_url, 1, fetch_timeout_seconds, cancel),
            self.get_queues_by_type(source_url, 2, fetch_timeout_seconds, cancel),
            self.get_queues_by_type(source_url, 3, fetch_timeout_seconds, cancel),
            self.get_active_schedules(source_url, fetch_timeout_seconds, cancel),
        )?;

        let mut all_queues: HashMap<i32, MykolaivOutageBinding> = HashMap::new();
        for q in t1.into_iter().chain(t2).chain(t3) {
            if q.outage_id > 0 {
                all_queues.entry(q.outage_id).or_insert(q);
            }
        }

        let now_utc = self.clock.now_utc();
        let mut current_series: Vec<&MykolaivScheduleSeriesDto> = active_schedules
            .iter()
            .filter(|s| {
                matches!(
                    (
                        s.from.as_deref().and_then(parse_mykolaiv_timestamp),
                        s.to.as_deref().and_then(parse_mykolaiv_timestamp),
                    ),
                    (Some(from_utc), Some(to_utc)) if now_utc >= from_utc && now_utc <= to_utc
                )
            })
            .flat_map(|s| s.series.iter().flatten())
            .filter(|series| series.outage_queue_id > 0)
            .collect();

        if current_series.is_empty() {
            current_series = active_schedules
                .iter()
                .flat_map(|s| s.series.iter().flatten())
                .filter(|series| series.outage_queue_id > 0)
                .collect();
        }

        let active_queue_ids: HashSet<i32> =
            current_series.iter().map(|x| x.outage_queue_id).collect();
        let active_type_id = select_active_type_id(&active_queue_ids, &all_queues);
        let active_type_label = resolve_outage_type_label(active_type_id);

        let mut update_timestamp_utc: Option<DateTime<Utc>> = None;
        for series in current_series {
            if let Some(updated) = series
                .updated_at
                .as_deref()
                .and_then(parse_mykolaiv_timestamp)
            {
                if update_timestamp_utc.is_none_or(|prev| updated > prev) {
                    update_timestamp_utc = Some(updated);
                }
            }
        }

        let profile = MykolaivActiveProfile {
            checked_at_utc: now_utc,
            active_schedules,
            queue_by_id: all_queues,
            active_queue_ids,
            active_type_id,
            active_type_label,
            update_timestamp_utc,
        };

        let gen_after = self.current_generation(source_url);
        if gen_after != gen {
            return Ok(profile);
        }
        let mut guard = self.caches.lock();
        insert_bounded_cache(
            &mut guard.active_profile_by_source,
            source_key,
            CachedEntry {
                value: profile.clone(),
                updated_at_utc: self.clock.now_utc(),
                generation: gen_after,
            },
            OUTAGE_CACHE_TTL_SECS,
            MAX_SOURCE_CACHE_ENTRIES,
        );
        Ok(profile)
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        source_url: &str,
        path: impl AsRef<str>,
        fetch_timeout_seconds: i32,
        cancel: &CancellationToken,
    ) -> Result<T, CollectorError> {
        let uri = build_api_uri(source_url, path.as_ref())?;
        let timeout_secs = u64::try_from(fetch_timeout_seconds.max(10)).unwrap_or(10);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

        let _lease = if let Some(ref coord) = self.coordinator {
            Some(
                coord
                    .acquire(source_url, COORDINATOR_PACE_INTERVAL, cancel.clone())
                    .await
                    .map_err(|err| match err {
                        CoordinatorError::SourceUnavailable(unavailable) => {
                            CollectorError::SourceUnavailable(unavailable)
                        }
                        CoordinatorError::InvalidArgument(e) => {
                            CollectorError::InvalidInput(e.to_string())
                        }
                        CoordinatorError::Canceled => CollectorError::Canceled,
                    })?,
            )
        } else {
            None
        };

        if cancel.is_cancelled() {
            return Err(CollectorError::Canceled);
        }

        let req = self
            .http
            .get(uri.clone())
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .header(ACCEPT, "application/json");

        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CollectorError::Canceled),
            _ = tokio::time::sleep_until(deadline) => {
                return Err(CollectorError::Mykolaiv(format!(
                    "Mykolaiv API request timed out ({}).",
                    uri.path()
                )));
            }
            res = req.send() => match res {
                Ok(resp) => resp,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(CollectorError::Canceled);
                    }
                    return Err(CollectorError::Mykolaiv(format!(
                        "Mykolaiv API transport error ({}): {}",
                        uri.path(),
                        err.without_url()
                    )));
                }
            }
        };

        let status = response.status();
        let retry_after = parse_retry_after_headers(response.headers(), self.clock.now_utc());
        let bytes = read_bounded_body(
            response,
            MAX_MYKOLAIV_RESPONSE_BYTES,
            cancel,
            Some(deadline),
        )
        .await
        .map_err(|err| match err {
            BoundedReadError::Canceled => CollectorError::Canceled,
            BoundedReadError::Timeout => CollectorError::Mykolaiv(format!(
                "Mykolaiv API response read timed out ({}).",
                uri.path()
            )),
            BoundedReadError::TooLarge => CollectorError::Mykolaiv(format!(
                "Mykolaiv API response exceeded size limit ({}).",
                uri.path()
            )),
            BoundedReadError::Transport => CollectorError::Mykolaiv(format!(
                "Mykolaiv API response read failed ({}).",
                uri.path()
            )),
        })?;

        let text = String::from_utf8_lossy(&bytes);
        if let Some(ref coord) = self.coordinator {
            if matches!(status.as_u16(), 403 | 429)
                || status.is_server_error()
                || is_protection_page(&text)
            {
                let retry_at = coord
                    .suspend(
                        source_url,
                        Duration::from_secs(5 * 60),
                        Duration::from_secs(30 * 60),
                        retry_after,
                    )
                    .unwrap_or_else(|_| self.clock.now_utc() + chrono::Duration::minutes(5));
                return Err(CollectorError::SourceUnavailable(
                    DtekSourceUnavailableError::new(
                        source_url,
                        retry_at,
                        Some("Mykolaiv API temporarily rejected requests.".to_string()),
                    ),
                ));
            }
        }

        if !status.is_success() {
            return Err(CollectorError::Mykolaiv(format!(
                "Mykolaiv API call failed: {} ({}).",
                status.as_u16(),
                uri.path()
            )));
        }

        let parsed: T = serde_json::from_slice(&bytes).map_err(|_| {
            CollectorError::Mykolaiv(format!(
                "Mykolaiv API returned invalid JSON at {}.",
                uri.path()
            ))
        })?;

        if let Some(ref coord) = self.coordinator {
            let _ = coord.record_success(source_url);
        }
        Ok(parsed)
    }
}

fn failed_worker_lookup(error: &str) -> MykolaivWorkerLookup {
    MykolaivWorkerLookup {
        result: DtekAddressLookupResult {
            success: false,
            error: Some(error.to_string()),
            ..DtekAddressLookupResult::default()
        },
        audit: MykolaivLookupAudit::default(),
    }
}

fn build_api_uri(source_url: &str, path: &str) -> Result<Url, CollectorError> {
    let source = Url::parse(source_url)
        .map_err(|_| CollectorError::InvalidInput(format!("Invalid source URL: {source_url}")))?;
    let origin = source.origin().ascii_serialization();
    if origin == "null" {
        return Err(CollectorError::InvalidInput(format!(
            "Invalid source URL origin: {source_url}"
        )));
    }
    let normalized_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Url::parse(&format!("{origin}{normalized_path}"))
        .map_err(|_| CollectorError::InvalidInput(format!("Invalid Mykolaiv path: {path}")))
}

fn build_source_key(source_url: &str) -> String {
    match Url::parse(source_url) {
        Ok(u) => {
            let origin = u.origin().ascii_serialization();
            if origin == "null" {
                source_url.trim().to_string()
            } else {
                origin.trim_end_matches('/').to_string()
            }
        }
        Err(_) => source_url.trim().to_string(),
    }
}

fn build_address_lookup_cache_key(lookup: &DtekAddressLookupRequest, include_city: bool) -> String {
    let city = if include_city {
        normalize_lookup_part(&lookup.city)
    } else {
        String::new()
    };
    format!(
        "{}|{}|{}",
        city,
        normalize_lookup_part(&lookup.street),
        normalize_house(&lookup.house)
    )
}

fn resolve_house_entries(
    houses: &[MykolaivHouseRef],
    requested_house: &str,
) -> Option<(Vec<MykolaivHouseRef>, String)> {
    let req_trimmed = requested_house.trim();
    if houses.is_empty() || req_trimmed.is_empty() {
        return None;
    }

    let exact: Vec<MykolaivHouseRef> = houses
        .iter()
        .filter(|h| ordinal_ignore_case_eq(&h.name, req_trimmed))
        .cloned()
        .collect();
    if let Some(first) = exact.first() {
        let name = first.name.clone();
        return Some((exact, name));
    }

    let normalized_req = normalize_house(req_trimmed);
    let normalized: Vec<MykolaivHouseRef> = houses
        .iter()
        .filter(|h| normalize_house(&h.name) == normalized_req)
        .cloned()
        .collect();
    if let Some(first) = normalized.first() {
        let name = first.name.clone();
        return Some((normalized, name));
    }

    let mut distinct_names: Vec<&str> = Vec::new();
    for h in houses {
        if !distinct_names
            .iter()
            .any(|existing| ordinal_ignore_case_eq(existing, &h.name))
        {
            distinct_names.push(&h.name);
        }
    }
    if let [only_name] = distinct_names.as_slice() {
        let single_name = only_name.trim().to_string();
        if !single_name.is_empty() {
            let matching: Vec<MykolaivHouseRef> = houses
                .iter()
                .filter(|h| ordinal_ignore_case_eq(&h.name, &single_name))
                .cloned()
                .collect();
            if !matching.is_empty() {
                return Some((matching, single_name));
            }
        }
    }

    None
}

fn resolve_city_name<'a, I>(known_cities: I, requested_city: &str) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let trimmed = requested_city.trim();
    if trimmed.is_empty() {
        return None;
    }
    let list: Vec<&str> = known_cities.into_iter().collect();
    if let Some(exact) = list.iter().find(|c| ordinal_ignore_case_eq(c, trimmed)) {
        return Some((*exact).to_string());
    }
    let normalized = normalize_lookup_part(trimmed);
    list.iter()
        .find(|c| normalize_lookup_part(c) == normalized)
        .map(|c| (*c).to_string())
}

fn select_active_type_id(
    active_queue_ids: &HashSet<i32>,
    queue_by_id: &HashMap<i32, MykolaivOutageBinding>,
) -> Option<i32> {
    let mut counts: HashMap<i32, usize> = HashMap::new();
    for queue_id in active_queue_ids {
        let Some(binding) = queue_by_id.get(queue_id) else {
            continue;
        };
        if binding.outage_type_id <= 0 {
            continue;
        }
        *counts.entry(binding.outage_type_id).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .min_by(|(ta, ca), (tb, cb)| {
            cb.cmp(ca)
                .then_with(|| outage_type_priority(*ta).cmp(&outage_type_priority(*tb)))
        })
        .map(|(type_id, _)| type_id)
}

fn resolve_outage_type_label(type_id: Option<i32>) -> String {
    match type_id {
        Some(1) => "ГАВ".to_string(),
        Some(2) => "СГАВ".to_string(),
        Some(3) => "ГПВ".to_string(),
        None => "Невідомий".to_string(),
        Some(other) => format!("TYPE_{other}"),
    }
}

fn outage_type_priority(type_id: i32) -> i32 {
    match type_id {
        2 => 0,
        1 => 1,
        3 => 2,
        _ => 3,
    }
}

fn normalize_group_key(input: &str) -> String {
    if input.trim().is_empty() {
        return "GPV1.1".to_string();
    }
    if let Some(re) = NORMALIZE_GPV_RE.as_ref() {
        if let Some(caps) = re.captures(input) {
            if let (Some(maj), Some(min)) = (caps.get(1), caps.get(2)) {
                return format!("GPV{}.{}", maj.as_str(), min.as_str());
            }
        }
    }
    if let Some(re) = PLAIN_GROUP_RE.as_ref() {
        if let Some(caps) = re.captures(input) {
            if let (Some(maj), Some(min)) = (caps.get(1), caps.get(2)) {
                return format!("GPV{}.{}", maj.as_str(), min.as_str());
            }
        }
    }
    input.trim().to_uppercase()
}

fn build_group_label(group_key: &str) -> String {
    if let Some(re) = NORMALIZE_GPV_RE.as_ref() {
        if let Some(caps) = re.captures(group_key) {
            if let (Some(maj), Some(min)) = (caps.get(1), caps.get(2)) {
                return format!("Група {}.{}", maj.as_str(), min.as_str());
            }
        }
    }
    group_key.to_string()
}

fn init_slot_states(slots: &[MykolaivTimeSeriesDto]) -> BTreeMap<String, &'static str> {
    slots
        .iter()
        .map(|slot| (slot.id.to_string(), "yes"))
        .collect()
}

fn map_series_state(source_state: Option<&str>) -> &'static str {
    let Some(raw) = source_state.map(str::trim).filter(|s| !s.is_empty()) else {
        return "unknown";
    };
    let normalized = raw.replace(['-', ' '], "_").to_uppercase();
    match normalized.as_str() {
        "SURE_OFF" | "OFF" | "ACTUAL_OFF" | "CURRENT_OFF" | "PLANNED_OFF" | "ACTIVE_OUTAGE"
        | "CURRENT_OUTAGE" | "OUTAGE" => return "no",
        "PROBABLY_OFF" | "POSSIBLE_OFF" | "POSSIBLE_SUPPLY" => return "maybe",
        // The operator publishes this underneath more specific entries for the same slot.
        "POSSIBLE_OUTAGE" => return "possible_outage",
        "ENABLE" | "ON" | "POWER_ON" => return "yes",
        _ => {}
    }

    let lowered = raw.to_lowercase();
    if (lowered.contains("запланован")
        || lowered.contains("актуальн")
        || lowered.contains("поточн"))
        && lowered.contains("відключ")
    {
        return "no";
    }
    if lowered.contains("можлив") {
        return "maybe";
    }
    if matches!(lowered.as_str(), "є світло" | "світло є") {
        return "yes";
    }
    "unknown"
}

fn state_priority(state: &str) -> i32 {
    match state {
        "no" => 4,
        "maybe" => 3,
        "unknown" => 2,
        "yes" => 1,
        _ => 0, // possible_outage
    }
}

fn parse_mykolaiv_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::from_naive_utc_and_offset(ndt, Utc));
        }
    }
    None
}

fn normalize_time_label(value: Option<&str>) -> Result<String, CollectorError> {
    let invalid = || CollectorError::Mykolaiv("Invalid schedule time.".into());
    let raw = value.ok_or_else(invalid)?.trim();
    let clock = raw
        .strip_suffix(":00")
        .filter(|s| s.contains(':'))
        .unwrap_or(raw);
    let (h, m) = clock.split_once(':').ok_or_else(invalid)?;
    if !(1..=2).contains(&h.len())
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !matches!(m, "00" | "30")
    {
        return Err(invalid());
    }
    let hour = h.parse::<u8>().map_err(|_| invalid())?;
    if hour > 24 || (hour == 24 && m != "00") {
        return Err(invalid());
    }
    Ok(format!("{hour:02}:{m}"))
}

fn to_kyiv_day_epoch(timestamp_utc: DateTime<Utc>) -> i64 {
    let date = utc_to_local_date(timestamp_utc, KYIV_TZ);
    local_day_epoch(date, KYIV_TZ)
}

fn resolve_today_epoch(day_epochs: &[i64], now_utc: DateTime<Utc>) -> Option<i64> {
    if day_epochs.is_empty() {
        return None;
    }
    let now_epoch = to_kyiv_day_epoch(now_utc);
    if day_epochs.contains(&now_epoch) {
        return Some(now_epoch);
    }
    day_epochs
        .iter()
        .copied()
        .find(|&e| e >= now_epoch)
        .or_else(|| day_epochs.first().copied())
}

fn normalize_lookup_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
        .replace('\\', "/")
}

fn normalize_house(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    value
        .trim()
        .to_uppercase()
        .replace(' ', "")
        .replace(['\\', '-'], "/")
}

fn is_protection_page(body: &str) -> bool {
    if body.trim().is_empty() {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("_incapsula_resource")
        || lower.contains("incapsula incident id")
        || lower.contains("request unsuccessful")
        || lower.contains("cf-browser-verification")
        || lower.contains("ddos-guard")
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::clock::test_clock::MockClock;

    fn test_http() -> anyhow::Result<reqwest::Client> {
        Ok(reqwest::Client::builder().no_proxy().build()?)
    }

    #[test]
    fn is_mykolaiv_source_checks_host_case_insensitively() {
        assert!(is_mykolaiv_source("https://off.energy.mk.ua/"));
        assert!(is_mykolaiv_source("https://OFF.ENERGY.MK.UA/api/test"));
        assert!(!is_mykolaiv_source(
            "https://www.dtek-kem.com.ua/ua/shutdowns"
        ));
        assert!(!is_mykolaiv_source("not-a-url"));
    }

    #[tokio::test]
    async fn fetch_schedule_json_normalizes_mykolaiv_into_dtek_discon_schedule(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/outage-queue/by-type/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/outage-queue/by-type/2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/outage-queue/by-type/3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": 31, "name": "1.1", "type_id": 3, "enabled": 1 },
                { "id": 32, "name": "2.1", "type_id": 3, "enabled": 1 }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/schedule/time-series"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": 1, "start": "00:00:00", "end": "00:30:00" },
                { "id": 2, "start": "00:30:00", "end": "01:00:00" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v2/schedule/active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "id": 100,
                    "from": "2026-10-21T00:00:00Z",
                    "to": "2026-10-21T23:59:59Z",
                    "series": [
                        { "id": 1, "time_series_id": 1, "outage_queue_id": 31, "type": "PROBABLY_OFF", "updated_at": "2026-10-21T08:00:00Z" },
                        { "id": 2, "time_series_id": 1, "outage_queue_id": 31, "type": "SURE_OFF", "updated_at": "2026-10-21T09:30:00Z" },
                        { "id": 3, "time_series_id": 2, "outage_queue_id": 31, "type": "PROBABLY_OFF", "updated_at": "2026-10-21T08:00:00Z" }
                    ]
                }
            ])))
            .mount(&server)
            .await;

        let fixed_now = DateTime::parse_from_rfc3339("2026-10-21T10:00:00Z")?.with_timezone(&Utc);
        let clock = MockClock::new(fixed_now);
        let client = MykolaivClient::with_http_client(test_http()?, clock, None);
        let cancel = CancellationToken::new();

        let json_str = client
            .fetch_schedule_json(
                "mykolaiv_obl",
                &server.uri(),
                Some("Миколаївобленерго"),
                15,
                &cancel,
            )
            .await?;
        let parsed: Value = serde_json::from_str(&json_str)?;

        assert_eq!(parsed["regionId"], "mykolaiv_obl");
        assert_eq!(parsed["regionAffiliation"], "Миколаївобленерго");
        assert_eq!(parsed["updateTimestamp"], "21.10.2026 12:30");
        assert_eq!(parsed["activeOutageUpdatedAt"], "21.10.2026 12:30");
        assert_eq!(parsed["activeOutageTypeId"], 3);
        assert_eq!(parsed["activeOutageType"], "ГПВ");
        assert_eq!(parsed["activeOutageTypeMismatch"], false);
        assert_eq!(parsed["preset"]["sch_names"]["GPV1.1"], "Група 1.1");
        assert_eq!(parsed["preset"]["sch_names"]["GPV2.1"], "Група 2.1");
        assert_eq!(
            parsed["preset"]["time_zone"]["1"],
            json!(["00:00-00:30", "00:00", "00:30"])
        );

        let today = parsed["fact"]["today"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("missing today"))?;
        let today_str = today.to_string();
        // Priority: SURE_OFF ("no") overrides PROBABLY_OFF ("maybe")
        assert_eq!(parsed["fact"]["data"][&today_str]["GPV1.1"]["1"], "no");
        assert_eq!(parsed["fact"]["data"][&today_str]["GPV1.1"]["2"], "maybe");
        // Missing group gets initialized to "yes"
        assert_eq!(parsed["fact"]["data"][&today_str]["GPV2.1"]["1"], "yes");
        assert_eq!(parsed["fact"]["data"][&today_str]["GPV2.1"]["2"], "yes");
        Ok(())
    }

    async fn mock_single_slot_schedule(active: Value) -> MockServer {
        mock_schedule(
            active,
            json!([{ "id": 1, "start": "00:00", "end": "00:30" }]),
        )
        .await
    }

    async fn mock_schedule(active: Value, slots: Value) -> MockServer {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/outage-queue/by-type/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/outage-queue/by-type/2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/outage-queue/by-type/3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": 31, "name": "3.2", "type_id": 3, "enabled": 1 }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/schedule/time-series"))
            .respond_with(ResponseTemplate::new(200).set_body_json(slots))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v2/schedule/active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(active))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn possible_outage_is_a_fallback_and_keeps_the_day_readable() -> anyhow::Result<()> {
        use dtek_core::display::ScheduleCaptionBuilder;

        let now = DateTime::parse_from_rfc3339("2026-12-18T16:40:10Z")?.with_timezone(&Utc);
        let day = to_kyiv_day_epoch(now);
        let clock = |i: i32| format!("{:02}:{:02}:00", i / 2 % 24, i % 2 * 30);
        let slots: Vec<_> = (1..=48)
            .map(|i| json!({"id":i, "start":clock(i-1), "end":clock(i)}))
            .collect();
        let cell =
            |slot, kind: &str| json!({"outage_queue_id":31, "time_series_id":slot, "type":kind});
        // As in the 18 December feed, possible windows overlap the detailed plan.
        let mut series = vec![
            cell(1, "PROBABLY_OFF"),
            cell(2, "OFF"),
            cell(3, "SURE_OFF"),
            cell(4, "ENABLE"),
        ];
        series.extend((1..=5).map(|i| cell(i, "POSSIBLE_OUTAGE")));
        series.push(cell(48, "POSSIBLE_OUTAGE"));
        for _ in 0..2 {
            let active = json!([{"from":"2026-12-17T22:00:00Z", "series":series}]);
            let server = mock_schedule(active, json!(slots)).await;
            let client = MykolaivClient::with_http_client(test_http()?, MockClock::new(now), None);
            let raw = client
                .fetch_schedule_json(
                    "mykolaiv_obl",
                    &server.uri(),
                    None,
                    15,
                    &CancellationToken::new(),
                )
                .await?;
            let mut root: Value = serde_json::from_str(&raw)?;
            let cells = ScheduleCaptionBuilder::build_half_hour_cells(&root, "GPV3.2", day);
            assert_eq!(cells, format!("21102{}2", "0".repeat(42)));
            let caption = |root: &Value| {
                ScheduleCaptionBuilder::build_all_groups(
                    root,
                    day,
                    None,
                    "Миколаївська обл.",
                    KYIV_TZ,
                    None,
                )
            };
            let built = caption(&root);
            assert!(built.has_complete_schedule && built.has_scheduled_outages);
            assert!(!built.caption.contains("Не вдалося прочитати"));
            root["fact"]["data"][day.to_string()]["GPV3.2"]["5"] = json!("unknown");
            assert!(caption(&root).caption.contains("Не вдалося прочитати"));
            series.reverse();
        }
        Ok(())
    }

    #[tokio::test]
    async fn damaged_schedule_never_becomes_an_empty_all_clear() -> anyhow::Result<()> {
        let now = DateTime::parse_from_rfc3339("2026-03-29T10:00:00Z")?.with_timezone(&Utc);
        let cancel = CancellationToken::new();
        for row in [
            json!({"from": "garbage", "series": []}),
            json!({"from": "2026-03-29T00:00:00Z"}),
            json!({"from": "2026-03-29T00:00:00Z", "series": [
                {"time_series_id": 999, "outage_queue_id": 31, "type": "OFF"}
            ]}),
        ] {
            let server = mock_single_slot_schedule(json!([row])).await;
            let client = MykolaivClient::with_http_client(test_http()?, MockClock::new(now), None);
            let result = client
                .fetch_schedule_json("mykolaiv_obl", &server.uri(), None, 15, &cancel)
                .await;
            assert!(matches!(result, Err(CollectorError::Mykolaiv(_))));
        }
        assert_eq!(map_series_state(Some("NEW_TYPE")), "unknown");
        assert_eq!(map_series_state(Some("Невідомо, чи є світло")), "unknown");
        assert_eq!(map_series_state(None), "unknown");
        assert!(state_priority("unknown") > state_priority("yes"));
        assert!(normalize_time_label(Some("99:99")).is_err());
        assert!(normalize_time_label(None).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn worker_confirms_tomorrow_only_on_independent_reads() -> anyhow::Result<()> {
        let today = json!({"from":"2026-03-29T00:00:00Z","series":[{"time_series_id":1,"outage_queue_id":31,"type":"OFF"}]});
        let tomorrow = json!({"from":"2026-03-29T21:00:00Z","series":[{"time_series_id":1,"outage_queue_id":31,"type":"SURE_OFF"}]});
        let server = mock_single_slot_schedule(json!([today])).await;
        // One response per network call. Reading the cached profile at 59s
        // must not consume another observation.
        let reads = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path("/api/v2/schedule/active"))
            .respond_with(move |_: &wiremock::Request| {
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let active = if matches!(n, 1 | 4 | 5) {
                    json!([today])
                } else {
                    json!([today, tomorrow])
                };
                ResponseTemplate::new(200).set_body_json(active)
            })
            .with_priority(1)
            .expect(8)
            .mount(&server)
            .await;
        let now = DateTime::parse_from_rfc3339("2026-03-29T10:00:00Z")?.with_timezone(&Utc);
        let clock = MockClock::new(now);
        let client = MykolaivClient::with_http_client(test_http()?, clock.clone(), None)
            .with_tomorrow_confirmation();
        let uri = server.uri();
        let cancel = CancellationToken::new();
        let read = || async {
            let json = client
                .fetch_schedule_json("mykolaiv_obl", &uri, None, 15, &cancel)
                .await
                .unwrap();
            serde_json::from_str::<Value>(&json).unwrap()
        };
        let key = local_day_epoch(now.date_naive().succ_opt().unwrap(), KYIV_TZ);
        let has = |v: &Value| v["fact"]["data"][key.to_string()]["GPV3.2"]["1"] == "no";
        let first = read().await;
        assert_eq!(first["fact"]["data"].as_object().unwrap().len(), 1);
        assert!(!has(&first));
        clock.advance(Duration::from_secs(59));
        let cached = read().await;
        assert_eq!(first["checkedAt"], cached["checkedAt"]);
        assert!(!has(&cached));
        clock.advance(Duration::from_secs(1));
        let gone = read().await;
        assert!(!has(&gone) && gone.get("mykolaivWithdrawnDay").is_none());
        clock.advance(Duration::from_secs(60));
        assert!(!has(&read().await));
        clock.advance(Duration::from_secs(60));
        assert!(has(&read().await), "a single queue is sufficient");
        clock.advance(Duration::from_secs(60));
        assert!(read().await.get("mykolaivWithdrawnDay").is_none());
        clock.advance(Duration::from_secs(60));
        assert_eq!(read().await["mykolaivWithdrawnDay"], key);
        clock.advance(Duration::from_secs(60));
        assert!(!has(&read().await));
        clock.advance(Duration::from_secs(60));
        assert!(has(&read().await));
        Ok(())
    }

    #[tokio::test]
    async fn active_profile_expires_at_kyiv_midnight_even_within_ttl() -> anyhow::Result<()> {
        let server = mock_single_slot_schedule(json!([])).await;
        let before = DateTime::parse_from_rfc3339("2026-03-28T21:59:58Z")?.with_timezone(&Utc);
        let clock = MockClock::new(before);
        let client = MykolaivClient::with_http_client(test_http()?, clock.clone(), None);
        let cancel = CancellationToken::new();
        let first = client
            .get_active_profile(&server.uri(), 15, &cancel)
            .await?;
        clock.advance(std::time::Duration::from_secs(1));
        let cached = client
            .get_active_profile(&server.uri(), 15, &cancel)
            .await?;
        assert_eq!(cached.checked_at_utc, first.checked_at_utc);
        clock.advance(std::time::Duration::from_secs(1));
        let fresh = client
            .get_active_profile(&server.uri(), 15, &cancel)
            .await?;
        assert_eq!(fresh.checked_at_utc, before + chrono::Duration::seconds(2));
        Ok(())
    }

    #[tokio::test]
    async fn empty_active_schedules_emits_all_yes_today_and_tomorrow() -> anyhow::Result<()> {
        let server = mock_single_slot_schedule(json!([])).await;

        // Use Kyiv spring-forward DST transition day (2026-03-29 is 23h = 82_800s) to verify
        // tomorrow's epoch aligns to true Europe/Kyiv midnight rather than +86_400s.
        let fixed_now = DateTime::parse_from_rfc3339("2026-03-29T10:00:00Z")?.with_timezone(&Utc);
        let clock = MockClock::new(fixed_now);
        let client = MykolaivClient::with_http_client(test_http()?, clock, None);
        let cancel = CancellationToken::new();

        let json_str = client
            .fetch_schedule_json("mykolaiv_obl", &server.uri(), None, 15, &cancel)
            .await?;
        let parsed: Value = serde_json::from_str(&json_str)?;
        assert!(parsed["fact"]["update"].is_null());
        assert_eq!(parsed["checkedAt"], fixed_now.to_rfc3339());
        let data = parsed["fact"]["data"]
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("missing fact.data"))?;
        assert_eq!(data.len(), 2);
        let today_date = utc_to_local_date(fixed_now, KYIV_TZ);
        let expected_today = local_day_epoch(today_date, KYIV_TZ).to_string();
        let expected_tomorrow =
            local_day_epoch(today_date + chrono::Duration::days(1), KYIV_TZ).to_string();
        assert!(data.contains_key(&expected_today));
        assert!(data.contains_key(&expected_tomorrow));
        for day_val in data.values() {
            assert_eq!(day_val["GPV3.2"]["1"], "yes");
        }
        Ok(())
    }

    #[tokio::test]
    async fn address_hierarchy_and_group_resolution_use_rest_endpoints_and_cache(
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/addr/filii"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "idfilial": 1, "fullname": "Миколаївська" }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/addr/filii/1/ns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "idnaspunkt": 10, "naznaspunkt": "м. Миколаїв" }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/addr/ns/10/street"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "idstreet": 100, "nazstreet": "вул. Соборна" }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/addr/street/100/dom"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "iddom": 500, "nazdom": "12-А" }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/addr/dom/500/outage-queue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "outage": { "id": 31, "name": "4.2", "type_id": 3, "enabled": 1 },
                    "outageType": { "id": 3, "name": "ГПВ" }
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let client = MykolaivClient::with_http_client(test_http()?, SystemClock::shared(), None);
        let cancel = CancellationToken::new();

        let cities = client
            .fetch_city_candidates(&server.uri(), 15, &cancel)
            .await?;
        assert_eq!(cities.values, vec!["м. Миколаїв"]);

        // Second lookup hits cache (expect(1) on wiremock verifies no duplicate HTTP calls!)
        let resolved = client
            .resolve_address_group(
                MykolaivAddressQuery {
                    source_url: &server.uri(),
                    include_city: true,
                    city: "м. Миколаїв",
                    street: "вул. Соборна",
                    house: "12/а",
                    fetch_timeout_seconds: 15,
                },
                &cancel,
            )
            .await?;
        assert!(resolved.resolved);
        assert_eq!(resolved.group_key.as_deref(), Some("GPV4.2"));
        assert_eq!(resolved.group_label.as_deref(), Some("Група 4.2"));
        Ok(())
    }
}
