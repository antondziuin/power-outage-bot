//! Central DTEK Data API routing predicates, schedule batch isolation,
//! canonical URL normalization, binding matching, and local connection state restoration.
//!
//! Ported from `TelegramChannelOutageBotHostedService.DataApi.cs` and `.DataApiRouting.cs`.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use url::Url;

use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingCutoverState, BotDataApiBootstrapCheckpoint,
    BotDataApiBootstrapPhase, ChannelSubscriptionState, DtekDataApiSubscription,
};
use dtek_core::regions::{is_oe_region, source_id_for_region, supports_address_collection};

use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::{data_api_publication_config_fingerprint, data_api_settlement};
use crate::ports::{BotRuntimeConfig, DataApiStateStorePort};
use crate::state::{BotRuntimeState, DataApiCacheUpdate, StateCommand, StateHandle};

/// In-memory snapshot of local Data API routing state (checkpoint, bindings, cutovers,
/// operator approvals, and regional activations) safe to clone and read without locks.
#[derive(Debug, Clone, Default)]
pub struct DataApiRoutingState {
    pub bot_id: i64,
    pub checkpoint: Option<BotDataApiBootstrapCheckpoint>,
    pub saved_bindings: HashMap<String, BotDataApiBinding>,
    pub binding_cutovers: HashMap<String, BotDataApiBindingCutoverState>,
    pub operator_approvals: HashMap<String, String>,
    pub regional_activations: HashMap<String, String>,
}

impl DataApiRoutingState {
    /// Captures a cloneable snapshot of Data API routing metadata from `BotRuntimeState`.
    #[must_use]
    pub fn from_runtime(runtime: &BotRuntimeState, config: &BotRuntimeConfig) -> Self {
        Self {
            bot_id: resolve_data_api_bot_id(runtime.bot_user_id(), &config.bot.bot_token),
            checkpoint: runtime.data_api_checkpoint.clone(),
            saved_bindings: runtime.data_api_saved_bindings.clone(),
            binding_cutovers: runtime.data_api_binding_cutovers.clone(),
            operator_approvals: runtime.data_api_operator_approvals.clone(),
            regional_activations: runtime.data_api_regional_activations.clone(),
        }
    }

    /// Writes this routing snapshot back into single-owner `BotRuntimeState` caches.
    pub fn apply_to_runtime(&self, runtime: &mut BotRuntimeState) {
        runtime.data_api_checkpoint = self.checkpoint.clone();
        runtime.data_api_saved_bindings = self.saved_bindings.clone();
        runtime.data_api_binding_cutovers = self.binding_cutovers.clone();
        runtime.data_api_operator_approvals = self.operator_approvals.clone();
        runtime.data_api_regional_activations = self.regional_activations.clone();
        runtime.publish_routing_snapshot();
    }

    /// Returns `true` when automatic bootstrap registration has completed for the current
    /// `bot_id` and canonical Data API base URL.
    #[must_use]
    pub fn is_registration_ready(&self, config: &BotRuntimeConfig) -> bool {
        let Some(cp) = &self.checkpoint else {
            return false;
        };
        if cp.phase == BotDataApiBootstrapPhase::Pending
            || self.bot_id <= 0
            || cp.bot_id != self.bot_id
        {
            return false;
        }
        match (
            canonical_data_api_url(&cp.api_base_url),
            canonical_data_api_url(&config.data_api.base_url),
        ) {
            (Ok(cp_url), Ok(cfg_url)) => cp_url == cfg_url,
            _ => false,
        }
    }

    /// Returns `true` when the global Data API schedule cutover is active.
    #[must_use]
    pub fn is_schedules_active(&self, config: &BotRuntimeConfig) -> bool {
        if !config.data_api.automatic_bootstrap {
            return true;
        }
        self.is_registration_ready(config)
            && self
                .checkpoint
                .as_ref()
                .is_some_and(|cp| cp.phase == BotDataApiBootstrapPhase::Active)
    }

    /// Looks up a saved binding by `legacy_subscription_id` (exact, then ASCII case-insensitive).
    #[must_use]
    pub fn find_saved_binding(&self, subscription_id: &str) -> Option<&BotDataApiBinding> {
        if let Some(exact) = self.saved_bindings.get(subscription_id) {
            return Some(exact);
        }
        self.saved_bindings
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(subscription_id))
            .map(|(_, v)| v)
    }

    /// Looks up an activated cutover proof by `legacy_subscription_id` (exact, then case-insensitive).
    #[must_use]
    pub fn find_binding_cutover(
        &self,
        subscription_id: &str,
    ) -> Option<&BotDataApiBindingCutoverState> {
        if let Some(exact) = self.binding_cutovers.get(subscription_id) {
            return Some(exact);
        }
        self.binding_cutovers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(subscription_id))
            .map(|(_, v)| v)
    }

    /// Records an activated per-binding cutover proof in memory.
    pub fn remember_binding_cutover(&mut self, saved: BotDataApiBindingCutoverState) {
        if saved.activated_at_utc.is_some() {
            self.binding_cutovers
                .insert(saved.binding.legacy_subscription_id.clone(), saved);
        }
    }
}

/// Schedule sync batch isolated by `(region_id, use_api)` and per-personal-address isolation.
#[derive(Debug, Clone)]
pub struct DataApiScheduleBatch {
    pub region_id: String,
    pub use_api: bool,
    pub subscriptions: Vec<ChannelSubscriptionState>,
}

/// Resolves the numeric Telegram bot ID from cached `getMe` result or `bot_token` prefix
/// (`DataApi.cs:623-630`).
#[must_use]
pub fn resolve_data_api_bot_id(cached_bot_id: Option<i64>, bot_token: &str) -> i64 {
    if let Some(id) = cached_bot_id.filter(|&v| v > 0) {
        return id;
    }
    let Some((prefix, _)) = bot_token.split_once(':') else {
        return 0;
    };
    prefix.parse::<i64>().ok().filter(|&v| v > 0).unwrap_or(0)
}

/// Normalizes an absolute Data API URL to scheme + host + port + path without trailing slash
/// (`DataApiRouting.cs:18-19`: `Uri.GetLeftPart(UriPartial.Path).TrimEnd('/')`).
pub fn canonical_data_api_url(value: &str) -> BotResult<String> {
    let trimmed = value.trim();
    let mut parsed = Url::parse(trimmed)
        .map_err(|_| BotLogicError::Configuration("Invalid Data API base URL.".to_string()))?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(BotLogicError::Configuration(
            "Data API base URL must be an absolute HTTP or HTTPS URL.".to_string(),
        ));
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Strict canonical URL validation required for durable bootstrap checkpoints
/// (`BotDataApiStateStore.Bootstrap.cs:357-363`: HTTPS only, no userinfo/query/fragment).
pub fn canonical_bootstrap_api_url(value: &str) -> BotResult<String> {
    let trimmed = value.trim();
    if trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(BotLogicError::Configuration(
            "Bootstrap API base must be an absolute HTTPS URL without credentials, query or fragment."
                .to_string(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        BotLogicError::Configuration(
            "Bootstrap API base must be an absolute HTTPS URL without credentials, query or fragment."
                .to_string(),
        )
    })?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(BotLogicError::Configuration(
            "Bootstrap API base must be an absolute HTTPS URL without credentials, query or fragment."
                .to_string(),
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Returns `true` when Data API is requested and either automatic bootstrap is off or
/// initial registration has completed (`DataApi.cs:30`).
#[must_use]
pub fn data_api_enabled(config: &BotRuntimeConfig, routing: &DataApiRoutingState) -> bool {
    config.data_api.enabled
        && (!config.data_api.automatic_bootstrap || routing.is_registration_ready(config))
}

/// Returns `true` when `region_id` is served by Data API (`DataApi.cs:32`).
#[must_use]
pub fn uses_data_api(
    config: &BotRuntimeConfig,
    routing: &DataApiRoutingState,
    region_id: &str,
) -> bool {
    data_api_enabled(config, routing) && source_id_for_region(region_id).is_some()
}

/// Returns `true` when `sub` is a Data API personal address (house-level) publication
/// (`DataApi.cs:174-177`).
#[must_use]
pub fn is_data_api_personal_address(
    config: &BotRuntimeConfig,
    routing: &DataApiRoutingState,
    sub: &ChannelSubscriptionState,
) -> bool {
    uses_data_api(config, routing, &sub.region_id)
        && supports_address_collection(Some(&sub.region_id))
        && !sub.is_all_groups_subscription
        && !sub.house.trim().is_empty()
        && (!sub.street.trim().is_empty() || !sub.city.trim().is_empty())
}

/// Returns `true` when `local` and central `row` describe the exact same provider address
/// (`DataApi.cs:170-172`).
#[must_use]
pub fn data_api_address_matches(
    local: &ChannelSubscriptionState,
    row: &DtekDataApiSubscription,
) -> bool {
    source_id_for_region(&local.region_id) == Some(row.source_id.as_str())
        && data_api_settlement(&local.region_id, &local.city) == row.settlement
        && local.street == row.street
        && local.house == row.building
}

/// Computes the exact lowercase SHA-256 configuration fingerprint for a publication
/// (`DataApiRouting.cs:23-30`).
#[must_use]
pub fn data_api_publication_fingerprint(local: &ChannelSubscriptionState) -> String {
    data_api_publication_config_fingerprint(
        &local.subscription_id,
        local.owner_user_id,
        &local.region_id,
        &local.city,
        &local.street,
        &local.house,
        local.manual_group_key.as_deref(),
        local.is_all_groups_subscription,
    )
}

/// Exact structural equality check between an approved cutover binding and the current binding
/// (`DataApiRouting.cs:32-36`).
#[must_use]
pub fn data_api_cutover_binding_matches(
    approved: &BotDataApiBinding,
    current: &BotDataApiBinding,
) -> bool {
    approved.bot_id == current.bot_id
        && approved.legacy_subscription_id == current.legacy_subscription_id
        && approved.telegram_user_id == current.telegram_user_id
        && approved.user_subscription_id == current.user_subscription_id
        && approved.address_id == current.address_id
        && approved.source_id == current.source_id
        && approved.settlement == current.settlement
        && approved.street == current.street
        && approved.building == current.building
        && approved.mapping_generation == current.mapping_generation
}

/// Resolves the central Data API personal address row explicitly bound to `local`
/// (`DataApi.cs:272-292`). Never falls back to address-only matching so deleted/recreated
/// addresses cannot silently reconnect an old publication.
#[must_use]
pub fn resolve_binding_address<'a>(
    routing: &DataApiRoutingState,
    local: &ChannelSubscriptionState,
    rows: &'a [DtekDataApiSubscription],
) -> Option<&'a DtekDataApiSubscription> {
    let saved = routing.find_saved_binding(&local.subscription_id)?;
    if saved.bot_id != routing.bot_id || saved.telegram_user_id != local.owner_user_id {
        return None;
    }
    rows.iter().find(|candidate| {
        candidate.id == saved.user_subscription_id && data_api_address_matches(local, candidate)
    })
}

/// Determines whether `local` should currently publish via the central Data API
/// (`DataApiRouting.cs:43-73`), checking OE regions, bootstrap checkpoint phase,
/// operator approvals, regional activations, and per-binding cutover proofs.
#[must_use]
pub fn is_data_api_publication_active(
    config: &BotRuntimeConfig,
    routing: &DataApiRoutingState,
    local: &ChannelSubscriptionState,
    now_utc: DateTime<Utc>,
) -> bool {
    if !uses_data_api(config, routing, &local.region_id) {
        return false;
    }
    // OE_OUTAGE_DATA queues have no legacy supplier route or personal address to migrate.
    if is_oe_region(Some(&local.region_id)) {
        return true;
    }
    let Ok(cfg_url) = canonical_data_api_url(&config.data_api.base_url) else {
        return false;
    };
    if config.data_api.automatic_bootstrap {
        let Some(cp) = &routing.checkpoint else {
            return false;
        };
        if cp.phase == BotDataApiBootstrapPhase::Pending
            || cp.bot_id != routing.bot_id
            || canonical_data_api_url(&cp.api_base_url).ok().as_deref() != Some(cfg_url.as_str())
        {
            return false;
        }
    } else {
        return true;
    }

    let fp = data_api_publication_fingerprint(local);
    if !is_data_api_personal_address(config, routing, local) {
        if routing
            .operator_approvals
            .get(&local.subscription_id)
            .is_some_and(|v| v == &fp)
        {
            return true;
        }
        if routing
            .regional_activations
            .get(&local.subscription_id)
            .is_some_and(|v| v == &fp)
        {
            return true;
        }
        if routing.is_schedules_active(config) {
            return true;
        }
        if let Some(registered_at) = routing
            .checkpoint
            .as_ref()
            .and_then(|cp| cp.registered_at_utc)
        {
            return local.created_at_utc >= registered_at
                && local.created_at_utc <= now_utc + Duration::seconds(30);
        }
        return false;
    }

    let Some(approved) = routing.find_binding_cutover(&local.subscription_id) else {
        return false;
    };
    let Some(binding) = routing.find_saved_binding(&local.subscription_id) else {
        return false;
    };

    approved.activated_at_utc.is_some()
        && canonical_data_api_url(&approved.api_base_url)
            .ok()
            .as_deref()
            == Some(cfg_url.as_str())
        && approved.configuration_fingerprint == fp
        && binding.bot_id == routing.bot_id
        && binding.telegram_user_id == local.owner_user_id
        && source_id_for_region(&local.region_id) == Some(binding.source_id.as_str())
        && data_api_settlement(&local.region_id, &local.city) == binding.settlement
        && local.street == binding.street
        && local.house == binding.building
        && data_api_cutover_binding_matches(&approved.binding, binding)
}

/// Returns `true` if any enabled Data API personal address publication has not yet cut over
/// (`DataApiRouting.cs:75-76`).
#[must_use]
pub fn needs_binding_readiness(
    config: &BotRuntimeConfig,
    routing: &DataApiRoutingState,
    subscriptions: &[ChannelSubscriptionState],
    now_utc: DateTime<Utc>,
) -> bool {
    subscriptions.iter().any(|local| {
        local.enabled
            && is_data_api_personal_address(config, routing, local)
            && !is_data_api_publication_active(config, routing, local, now_utc)
    })
}

/// Groups publications into schedule sync batches, isolating each Data API personal address
/// into its own single-row batch so per-house hourly facts never leak into shared regional graphs
/// (`DataApiRouting.cs:150-181`).
#[must_use]
pub fn group_data_api_schedule_batches(
    config: &BotRuntimeConfig,
    routing: &DataApiRoutingState,
    subscriptions: &[ChannelSubscriptionState],
    now_utc: DateTime<Utc>,
) -> Vec<DataApiScheduleBatch> {
    // Group by (region_id lowercase, use_api), preserving insertion order deterministically.
    let mut group_order: Vec<(String, bool, String)> = Vec::new();
    let mut grouped: HashMap<(String, bool), Vec<ChannelSubscriptionState>> = HashMap::new();

    for local in subscriptions {
        let use_api = is_data_api_publication_active(config, routing, local, now_utc);
        let key = (local.region_id.to_ascii_lowercase(), use_api);
        if !grouped.contains_key(&key) {
            group_order.push((key.0.clone(), key.1, local.region_id.clone()));
        }
        grouped.entry(key).or_default().push(local.clone());
    }

    let mut batches = Vec::new();
    for (region_lower, use_api, display_region) in group_order {
        let Some(rows) = grouped.remove(&(region_lower, use_api)) else {
            continue;
        };
        if !use_api {
            batches.push(DataApiScheduleBatch {
                region_id: display_region,
                use_api: false,
                subscriptions: rows,
            });
            continue;
        }

        let mut regional = Vec::new();
        for row in rows {
            if is_data_api_personal_address(config, routing, &row) {
                batches.push(DataApiScheduleBatch {
                    region_id: display_region.clone(),
                    use_api: true,
                    subscriptions: vec![row],
                });
            } else {
                regional.push(row);
            }
        }
        if !regional.is_empty() {
            batches.push(DataApiScheduleBatch {
                region_id: display_region,
                use_api: true,
                subscriptions: regional,
            });
        }
    }

    batches
}

/// Restores checkpoint, saved bindings, binding cutovers, operator approvals, and regional
/// activations from `data_api_store`, optionally syncing them into `BotRuntimeState` via
/// `StateHandle` without holding any locks across `.await`
/// (`DataApiBootstrap.cs:124-147`, `DataApiRouting.cs:78-93`).
pub async fn restore_local_connection_state(
    db_path: &Path,
    config: &BotRuntimeConfig,
    bot_id: i64,
    data_api_store: &dyn DataApiStateStorePort,
    state_handle: Option<&StateHandle>,
) -> BotResult<DataApiRoutingState> {
    let mut routing = DataApiRoutingState {
        bot_id,
        ..DataApiRoutingState::default()
    };
    if !config.data_api.enabled || bot_id <= 0 {
        return Ok(routing);
    }

    let api_url = canonical_data_api_url(&config.data_api.base_url)?;
    let checkpoint = if config.data_api.automatic_bootstrap {
        data_api_store
            .get_bootstrap(db_path, &api_url, bot_id)
            .await?
    } else {
        None
    };

    let should_restore_mappings = !config.data_api.automatic_bootstrap
        || checkpoint
            .as_ref()
            .is_some_and(|cp| cp.phase != BotDataApiBootstrapPhase::Pending);

    routing.checkpoint = checkpoint.clone();

    if should_restore_mappings {
        routing.saved_bindings = data_api_store.get_bindings(db_path, bot_id).await?;
        routing.operator_approvals = data_api_store
            .get_operator_approvals(db_path, &api_url, bot_id)
            .await?;
        routing.regional_activations = data_api_store
            .get_regional_activations(db_path, &api_url, bot_id)
            .await?;
        let cutovers = data_api_store
            .get_binding_cutovers(db_path, &api_url, bot_id)
            .await?;
        for saved in cutovers {
            routing.remember_binding_cutover(saved);
        }
    }

    if let Some(handle) = state_handle {
        sync_routing_state_to_handle(&routing, handle)?;
    }

    Ok(routing)
}

/// Pushes the restored `DataApiRoutingState` into `BotRuntimeState` via `StateCommand::UpdateDataApiCache`.
pub fn sync_routing_state_to_handle(
    routing: &DataApiRoutingState,
    state_handle: &StateHandle,
) -> BotResult<()> {
    state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
        DataApiCacheUpdate {
            checkpoint: routing.checkpoint.clone(),
            saved_bindings: Some(routing.saved_bindings.clone()),
            operator_approvals: Some(routing.operator_approvals.clone()),
            ..DataApiCacheUpdate::default()
        },
    )))?;
    for cutover in routing.binding_cutovers.values() {
        if cutover.activated_at_utc.is_some() {
            state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
                DataApiCacheUpdate {
                    cutover_upsert: Some(cutover.clone()),
                    ..DataApiCacheUpdate::default()
                },
            )))?;
        }
    }
    for (sub_id, fp) in &routing.regional_activations {
        state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
            DataApiCacheUpdate {
                regional_activation: Some((sub_id.clone(), fp.clone())),
                ..DataApiCacheUpdate::default()
            },
        )))?;
    }
    Ok(())
}

/// Maps a Data API error to a safe, user-facing Ukrainian message (`DataApi.cs:348-359`).
#[must_use]
pub fn data_api_failure_text(error: &BotLogicError) -> &'static str {
    const PENDING_BUILDINGS_MSG: &str =
        "Завантажуємо будинки цієї вулиці. Повторіть збереження за хвилину; адресу ще не додано.";
    match error {
        BotLogicError::DataApi { classification, .. } => match classification.as_str() {
            "address_limit_reached" => {
                "Досягнуто ліміту адрес. Видаліть зайву адресу в розділі «Адреси» (/manage) або зверніться до адміністратора."
            }
            "user_disabled" => "Ваш обліковий запис вимкнено адміністратором.",
            "street_not_found" => "Вулиця відсутня в останньому довіднику постачальника.",
            "building_not_found" => "Будинку немає в останньому збереженому списку цієї вулиці.",
            "admin_collection_paused" => "Збір даних цієї адреси призупинено адміністратором.",
            _ => "Сервіс тимчасово недоступний. Повторіть спробу пізніше.",
        },
        BotLogicError::InvalidInput(msg) if msg == PENDING_BUILDINGS_MSG => PENDING_BUILDINGS_MSG,
        _ => "Сервіс тимчасово недоступний. Повторіть спробу пізніше.",
    }
}
