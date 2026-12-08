//! Automatic first-connection Data API bootstrap, deterministic snapshot capture,
//! remote bot identity verification, and binding persistence.
//!
//! Ported from `TelegramChannelOutageBotHostedService.DataApiBootstrap.cs`
//! and `DtekDataApiClient.Bootstrap.cs`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use dtek_core::models::{
    BotDataApiBinding, BotDataApiBootstrapCheckpoint, BotDataApiBootstrapPhase,
    ChannelSubscriptionState, DtekDataApiBootstrapOwner, DtekDataApiBootstrapRequest,
    DtekDataApiBootstrapResult, DtekDataApiBootstrapStatus, DtekDataApiImportAddress,
    DtekDataApiImportResult,
};
use dtek_core::regions::{source_id_for_region, supports_address_collection};

use crate::data_api::routing::{
    canonical_bootstrap_api_url, restore_local_connection_state, sync_routing_state_to_handle,
    DataApiRoutingState,
};
use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::{data_api_settlement, sha256_lower};
use crate::ports::{BotRuntimeConfig, DataApiPort, DataApiStateStorePort};
use crate::state::{DataApiCacheUpdate, StateCommand, StateHandle};

/// Exclusive upper bound for valid Telegram IDs (`2^52`).
pub const MAX_TELEGRAM_ID_EXCLUSIVE: i64 = 4_503_599_627_370_496;
/// Maximum owners allowed in a single bootstrap request (`DtekDataApiClient.Bootstrap.cs:8`).
pub const MAXIMUM_BOOTSTRAP_OWNERS: usize = 5_000;
/// Maximum personal addresses allowed in a single bootstrap request.
pub const MAXIMUM_BOOTSTRAP_ADDRESSES: usize = 10_000;
/// Maximum legacy publication bindings allowed in a single bootstrap request.
pub const MAXIMUM_BOOTSTRAP_BINDINGS: usize = 20_000;
/// Maximum personal addresses allowed per owner import (`DtekDataApiClient.cs:15`).
pub const MAXIMUM_IMPORT_ADDRESSES: usize = 1_000;
/// Maximum external IDs allowed per owner import (`DtekDataApiClient.cs:16`).
pub const MAXIMUM_IMPORT_EXTERNAL_IDS: usize = 5_000;
/// Maximum external IDs allowed per single address (`DtekDataApiClient.Bootstrap.cs:126`).
pub const MAXIMUM_EXTERNAL_IDS_PER_ADDRESS: usize = 1_000;

/// Deterministic frozen snapshot serialized into `BotDataApiBootstrapCheckpoint::pending_snapshot_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataApiInitialSnapshot {
    pub bot_id: i64,
    pub owners: Vec<DtekDataApiBootstrapOwner>,
}

/// Outcome of one `ensure_first_connection` pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapOutcome {
    /// Data API or automatic bootstrap is disabled, or bot ID is not yet known.
    NotNeeded,
    /// Local registration checkpoint is verified and active/registered; updates can proceed.
    Ready {
        phase: BotDataApiBootstrapPhase,
        owners_count: i32,
        addresses_count: i32,
        bindings_count: i32,
    },
    /// Remote API already completed registration, but local checkpoint is missing; legacy stays enabled.
    RemoteAlreadyCompletedWithoutLocalCheckpoint,
    /// Server definitively rejected the bootstrap submission (`400`/`401`/`403`/`409`/`413`/`422`).
    Rejected {
        classification: String,
        allow_updates: bool,
    },
    /// Transient transport/availability error; caller may retry later.
    Waiting {
        classification: String,
        allow_updates: bool,
    },
}

impl BootstrapOutcome {
    /// Returns `true` when the main update loop may continue processing Telegram updates.
    #[must_use]
    pub fn allows_updates(&self) -> bool {
        match self {
            Self::NotNeeded
            | Self::Ready { .. }
            | Self::RemoteAlreadyCompletedWithoutLocalCheckpoint => true,
            Self::Rejected { allow_updates, .. } | Self::Waiting { allow_updates, .. } => {
                *allow_updates
            }
        }
    }
}

/// Sanitizes an address label for Data API bootstrap: strips control characters and truncates
/// to 100 UTF-16 code units without splitting Unicode scalar values (`DataApiBootstrap.cs:191-201`).
#[must_use]
pub fn bootstrap_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len().min(100));
    let mut utf16_len = 0usize;
    for ch in label.chars() {
        if ch.is_control() {
            continue;
        }
        let unit_len = ch.len_utf16();
        if utf16_len + unit_len > 100 {
            break;
        }
        out.push(ch);
        utf16_len += unit_len;
    }
    out
}

/// Captures a deterministic, validated initial bootstrap snapshot of all legacy DTEK personal
/// address publications (`DataApiBootstrap.cs:149-189`).
pub fn capture_initial_snapshot(
    bot_id: i64,
    subscriptions: &[ChannelSubscriptionState],
) -> BotResult<DataApiInitialSnapshot> {
    validate_telegram_id(bot_id)?;

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut rows: Vec<(&ChannelSubscriptionState, &'static str, String)> = Vec::new();

    for local in subscriptions {
        let lower_id = local.subscription_id.to_ascii_lowercase();
        if !seen_ids.insert(lower_id) {
            return Err(BotLogicError::InvalidInput(
                "Duplicate publication ID in current bot state.".to_string(),
            ));
        }
        let Some(source) = source_id_for_region(&local.region_id) else {
            continue;
        };
        if !supports_address_collection(Some(&local.region_id))
            || local.is_all_groups_subscription
            || (local.house.trim().is_empty()
                && local
                    .manual_group_key
                    .as_deref()
                    .is_some_and(|g| !g.trim().is_empty()))
        {
            continue;
        }
        let settlement = data_api_settlement(&local.region_id, &local.city).to_string();
        if !(1..MAX_TELEGRAM_ID_EXCLUSIVE).contains(&local.owner_user_id)
            || !key_fits(&local.subscription_id, 128, false)
            || !key_fits(&settlement, 256, source == "dtek-kyiv")
            || !key_fits(&local.street, 256, source != "dtek-kyiv")
            || !key_fits(&local.house, 128, false)
        {
            return Err(BotLogicError::InvalidInput(
                "An existing DTEK publication needs a valid owner and exact complete address before initial registration."
                    .to_string(),
            ));
        }
        rows.push((local, source, settlement));
    }

    // Group deterministically by owner_user_id -> (source_id, settlement, street, building).
    type AddressKey = (String, String, String, String);
    let mut by_owner: BTreeMap<i64, BTreeMap<AddressKey, Vec<&ChannelSubscriptionState>>> =
        BTreeMap::new();
    for (local, source, settlement) in &rows {
        let key = (
            (*source).to_string(),
            settlement.clone(),
            local.street.clone(),
            local.house.clone(),
        );
        by_owner
            .entry(local.owner_user_id)
            .or_default()
            .entry(key)
            .or_default()
            .push(*local);
    }

    let mut owners = Vec::with_capacity(by_owner.len());
    let mut total_addresses = 0usize;
    for (telegram_id, addr_map) in by_owner {
        if addr_map.len() > MAXIMUM_IMPORT_ADDRESSES {
            return Err(BotLogicError::InvalidInput(
                "The current subscription list exceeds the initial registration bounds."
                    .to_string(),
            ));
        }
        total_addresses += addr_map.len();
        let mut addresses = Vec::with_capacity(addr_map.len());
        for ((source_id, settlement, street, building), mut subs) in addr_map {
            // Sort subscriptions deterministically by subscription_id so first label is deterministic too.
            subs.sort_by(|a, b| a.subscription_id.cmp(&b.subscription_id));
            let label = subs
                .first()
                .map(|s| bootstrap_label(&s.address_label))
                .unwrap_or_default();
            let enabled = subs.iter().any(|s| s.enabled);
            let external_ids: Vec<String> = subs
                .into_iter()
                .map(|s| s.subscription_id.clone())
                .collect();
            addresses.push(DtekDataApiImportAddress {
                source_id,
                settlement,
                street,
                building,
                label,
                enabled,
                external_ids,
            });
        }
        owners.push(DtekDataApiBootstrapOwner {
            telegram_id,
            addresses,
        });
    }

    if owners.len() > MAXIMUM_BOOTSTRAP_OWNERS
        || total_addresses > MAXIMUM_BOOTSTRAP_ADDRESSES
        || rows.len() > MAXIMUM_BOOTSTRAP_BINDINGS
    {
        return Err(BotLogicError::InvalidInput(
            "The current subscription list exceeds the initial registration bounds.".to_string(),
        ));
    }

    let probe_req = DtekDataApiBootstrapRequest {
        bootstrap_id: Uuid::new_v4().hyphenated().to_string(),
        bot_id,
        owners: owners.clone(),
    };
    validate_bootstrap_request(&probe_req)?;

    Ok(DataApiInitialSnapshot { bot_id, owners })
}

/// Validates a bootstrap request against all API bounds and uniqueness invariants
/// (`DtekDataApiClient.Bootstrap.cs:105-132`).
pub fn validate_bootstrap_request(request: &DtekDataApiBootstrapRequest) -> BotResult<()> {
    validate_telegram_id(request.bot_id)?;
    parse_hyphenated_uuid(&request.bootstrap_id).ok_or_else(|| {
        BotLogicError::InvalidInput(
            "An immutable bootstrap UUID and at most 5000 owners are required.".to_string(),
        )
    })?;
    if request.owners.len() > MAXIMUM_BOOTSTRAP_OWNERS {
        return Err(BotLogicError::InvalidInput(
            "An immutable bootstrap UUID and at most 5000 owners are required.".to_string(),
        ));
    }

    let mut seen_owners: HashSet<i64> = HashSet::new();
    let mut global_bindings: HashSet<&str> = HashSet::new();
    let mut total_addresses = 0usize;

    for owner in &request.owners {
        validate_telegram_id(owner.telegram_id)?;
        if !seen_owners.insert(owner.telegram_id) {
            return Err(BotLogicError::InvalidInput(
                "Bootstrap owner IDs must be unique.".to_string(),
            ));
        }
        if owner.addresses.len() > MAXIMUM_IMPORT_ADDRESSES {
            return Err(BotLogicError::InvalidInput(
                "Import must contain at most 1000 unique addresses.".to_string(),
            ));
        }
        total_addresses += owner.addresses.len();
        if total_addresses > MAXIMUM_BOOTSTRAP_ADDRESSES {
            return Err(BotLogicError::InvalidInput(
                "Bootstrap allows at most 10000 personal addresses.".to_string(),
            ));
        }

        let mut owner_addrs: HashSet<(&str, &str, &str, &str)> = HashSet::new();
        let mut owner_ext_ids: HashSet<&str> = HashSet::new();
        for addr in &owner.addresses {
            if addr.source_id.trim().is_empty()
                || addr.building.trim().is_empty()
                || addr.external_ids.is_empty()
                || !owner_addrs.insert((
                    &addr.source_id,
                    &addr.settlement,
                    &addr.street,
                    &addr.building,
                ))
            {
                return Err(BotLogicError::InvalidInput(
                    "Import contains an invalid or duplicate address.".to_string(),
                ));
            }
            if addr.external_ids.len() > MAXIMUM_EXTERNAL_IDS_PER_ADDRESS {
                return Err(BotLogicError::InvalidInput(
                    "An address allows at most 1000 legacy IDs.".to_string(),
                ));
            }
            for ext_id in &addr.external_ids {
                if ext_id.trim().is_empty()
                    || !owner_ext_ids.insert(ext_id.as_str())
                    || owner_ext_ids.len() > MAXIMUM_IMPORT_EXTERNAL_IDS
                {
                    return Err(BotLogicError::InvalidInput(
                        "Import requires unique nonempty external IDs, at most 5000 in total."
                            .to_string(),
                    ));
                }
                if !global_bindings.insert(ext_id.as_str())
                    || global_bindings.len() > MAXIMUM_BOOTSTRAP_BINDINGS
                {
                    return Err(BotLogicError::InvalidInput(
                        "Bootstrap legacy IDs must be globally unique, at most 20000 in total."
                            .to_string(),
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Verifies that a remote `GET /telegram/bootstrap` status matches a local checkpoint's
/// `bot_id` and `bootstrap_id` (`DtekDataApiOperatorApprovalCommand.cs:48`).
pub fn verify_remote_bootstrap_identity(
    checkpoint: &BotDataApiBootstrapCheckpoint,
    remote: &DtekDataApiBootstrapStatus,
) -> BotResult<()> {
    let expected_uuid = parse_hyphenated_uuid(&checkpoint.bootstrap_id);
    let actual_uuid = remote
        .bootstrap_id
        .as_deref()
        .and_then(parse_hyphenated_uuid);
    if !remote.completed
        || remote.bot_id != Some(checkpoint.bot_id)
        || expected_uuid.is_none()
        || actual_uuid != expected_uuid
    {
        return Err(BotLogicError::DataApi {
            classification: "bootstrap_identity_mismatch".to_string(),
            status_code: None,
            retry_after_secs: None,
            message: "Remote Data API bootstrap identity (bot_id or bootstrap_id) does not match local checkpoint."
                .to_string(),
        });
    }
    Ok(())
}

/// Validates a remote bootstrap receipt against the immutable local request before accepting
/// any mappings (`DtekDataApiClient.Bootstrap.cs:29-103`).
pub fn validate_bootstrap_snapshot(
    status: &DtekDataApiBootstrapStatus,
    request: &DtekDataApiBootstrapRequest,
) -> BotResult<()> {
    validate_bootstrap_request(request)?;
    let expected_uuid = parse_hyphenated_uuid(&request.bootstrap_id);
    let actual_uuid = status
        .bootstrap_id
        .as_deref()
        .and_then(parse_hyphenated_uuid);
    if !status.completed
        || status.bot_id != Some(request.bot_id)
        || expected_uuid.is_none()
        || actual_uuid != expected_uuid
    {
        return Err(BotLogicError::DataApi {
            classification: "bootstrap_identity_mismatch".to_string(),
            status_code: None,
            retry_after_secs: None,
            message: "Remote bootstrap receipt bot_id or bootstrap_id does not match request."
                .to_string(),
        });
    }

    let Some(result) = &status.result else {
        if request.owners.is_empty() {
            return Ok(());
        }
        return Err(invalid_runtime_response(
            "Remote bootstrap response is missing result payload.",
        ));
    };

    let expected_owners: HashMap<i64, &DtekDataApiBootstrapOwner> =
        request.owners.iter().map(|o| (o.telegram_id, o)).collect();
    let mut seen_owners: HashSet<i64> = HashSet::new();

    for owner in &result.owners {
        let Some(original) = expected_owners.get(&owner.telegram_id) else {
            return Err(invalid_runtime_response(
                "Bootstrap response contains unexpected owner.",
            ));
        };
        if !seen_owners.insert(owner.telegram_id)
            || owner.dry_run
            || !owner.can_apply
            || !owner.issues.is_empty()
            || owner.existing_address_count < 0
            || owner.resulting_address_count < owner.existing_address_count
            || owner.address_limit < owner.resulting_address_count
        {
            return Err(invalid_runtime_response(
                "Bootstrap response owner state is invalid.",
            ));
        }
        validate_owner_import_result(&original.addresses, owner)?;
    }
    if seen_owners.len() != expected_owners.len() {
        return Err(invalid_runtime_response(
            "Bootstrap response is missing expected owners.",
        ));
    }

    validate_bootstrap_counts(result)
}

fn validate_owner_import_result(
    expected_addresses: &[DtekDataApiImportAddress],
    owner: &DtekDataApiImportResult,
) -> BotResult<()> {
    let requested: HashMap<(&str, &str, &str, &str), &DtekDataApiImportAddress> =
        expected_addresses
            .iter()
            .map(|a| {
                (
                    (
                        a.source_id.as_str(),
                        a.settlement.as_str(),
                        a.street.as_str(),
                        a.building.as_str(),
                    ),
                    a,
                )
            })
            .collect();
    let mut seen: HashSet<(&str, &str, &str, &str)> = HashSet::new();

    for item in &owner.subscriptions {
        let key = (
            item.source_id.as_str(),
            item.settlement.as_str(),
            item.street.as_str(),
            item.building.as_str(),
        );
        let Some(orig) = requested.get(&key) else {
            return Err(invalid_runtime_response(
                "Bootstrap response contains unexpected subscription address.",
            ));
        };
        if !seen.insert(key)
            || item.user_subscription_id.is_none_or(|id| id <= 0)
            || !matches!(item.action.as_str(), "create" | "link" | "existing")
            || item
                .catalog_presence
                .as_ref()
                .is_some_and(|p| !matches!(p.status.as_str(), "present" | "missing" | "unknown"))
            || item.external_ids.len() != orig.external_ids.len()
        {
            return Err(invalid_runtime_response(
                "Bootstrap response subscription item is invalid.",
            ));
        }
        let actual_ids: HashSet<&str> = item.external_ids.iter().map(String::as_str).collect();
        let expected_ids: HashSet<&str> = orig.external_ids.iter().map(String::as_str).collect();
        if actual_ids != expected_ids {
            return Err(invalid_runtime_response(
                "Bootstrap response external_ids do not match request.",
            ));
        }
    }

    if seen.len() != requested.len()
        || !owner.can_apply
        || (!expected_addresses.is_empty() && owner.user_id.is_none_or(|id| id <= 0))
    {
        return Err(invalid_runtime_response(
            "Bootstrap response subscription count or user_id mismatch.",
        ));
    }
    Ok(())
}

fn validate_bootstrap_counts(result: &DtekDataApiBootstrapResult) -> BotResult<()> {
    if result.owners.len() > MAXIMUM_BOOTSTRAP_OWNERS {
        return Err(invalid_runtime_response(
            "Too many owners in bootstrap result.",
        ));
    }
    let owners_count = result.owners.len() as i32;
    let addresses_count: usize = result.owners.iter().map(|o| o.subscriptions.len()).sum();
    let bindings_count: usize = result
        .owners
        .iter()
        .flat_map(|o| o.subscriptions.iter())
        .map(|s| s.external_ids.len())
        .sum();
    if result.owners_count != owners_count
        || result.personal_addresses_count != addresses_count as i32
        || result.legacy_bindings_count != bindings_count as i32
        || addresses_count > MAXIMUM_BOOTSTRAP_ADDRESSES
        || bindings_count > MAXIMUM_BOOTSTRAP_BINDINGS
        || result.limits_increased_count < 0
        || result.limits_increased_count > result.owners_count
    {
        return Err(invalid_runtime_response(
            "Bootstrap result counts mismatch.",
        ));
    }

    let mut unique_personal_ids: HashSet<i64> = HashSet::new();
    for owner in &result.owners {
        if !(1..MAX_TELEGRAM_ID_EXCLUSIVE).contains(&owner.telegram_id)
            || owner.dry_run
            || !owner.can_apply
            || !owner.issues.is_empty()
            || owner.user_id.is_some_and(|id| id <= 0)
            || (!owner.subscriptions.is_empty() && owner.user_id.is_none())
        {
            return Err(invalid_runtime_response(
                "Invalid owner entry in bootstrap result.",
            ));
        }
        for row in &owner.subscriptions {
            let Some(sub_id) = row.user_subscription_id.filter(|&id| id > 0) else {
                return Err(invalid_runtime_response("Missing user_subscription_id."));
            };
            if !unique_personal_ids.insert(sub_id) {
                return Err(invalid_runtime_response(
                    "Duplicate user_subscription_id in bootstrap result.",
                ));
            }
        }
    }
    Ok(())
}

/// Runs the automatic first-connection Data API bootstrap handshake (`DataApiBootstrap.cs:24-122`).
///
/// - Checks existing local checkpoint and verifies remote `get_bootstrap()` identity (`bot_id` + `bootstrap_id`).
/// - When no local checkpoint exists and remote has not completed, freezes a deterministic snapshot
///   of legacy personal address publications and submits it.
/// - Persists the registered checkpoint + saved bindings via `data_api_store` and updates
///   `BotRuntimeState` via `StateCommand::UpdateDataApiCache` without holding any locks across `.await`.
pub async fn ensure_first_connection(
    db_path: &Path,
    config: &BotRuntimeConfig,
    data_api: &dyn DataApiPort,
    data_api_store: &dyn DataApiStateStorePort,
    state_handle: &StateHandle,
    bot_id: i64,
    now_utc: DateTime<Utc>,
) -> BotResult<BootstrapOutcome> {
    if !config.data_api.enabled || !config.data_api.automatic_bootstrap || bot_id <= 0 {
        return Ok(BootstrapOutcome::NotNeeded);
    }

    let api_url = canonical_bootstrap_api_url(&config.data_api.base_url)?;
    let mut checkpoint = data_api_store
        .get_bootstrap(db_path, &api_url, bot_id)
        .await?;

    // If a Registered or Active local checkpoint already exists, verify remote identity when reachable,
    // restore local routing metadata, and sync to BotRuntimeState.
    if let Some(saved) = checkpoint
        .as_ref()
        .filter(|cp| cp.phase != BotDataApiBootstrapPhase::Pending)
    {
        match data_api.get_bootstrap().await {
            Ok(remote) => {
                verify_remote_bootstrap_identity(saved, &remote)?;
            }
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(err) => {
                warn!(
                    classification = err.kind_name(),
                    "Remote bootstrap verification skipped due to transient error; using local checkpoint."
                );
            }
        }
        let routing = restore_local_connection_state(
            db_path,
            config,
            bot_id,
            data_api_store,
            Some(state_handle),
        )
        .await?;
        let bindings_count = routing.saved_bindings.len() as i32;
        return Ok(BootstrapOutcome::Ready {
            phase: saved.phase,
            owners_count: 0,
            addresses_count: 0,
            bindings_count,
        });
    }

    if checkpoint.is_none() {
        let remote = match data_api.get_bootstrap().await {
            Ok(status) => status,
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(err) => {
                let classification = extract_classification(&err);
                warn!(
                    classification = %classification,
                    "Initial API probe waiting; legacy collection stays operational."
                );
                return Ok(BootstrapOutcome::Waiting {
                    classification,
                    allow_updates: true,
                });
            }
        };

        if remote.completed {
            warn!(
                "The API already has an initial bot registration, but the local checkpoint is absent. Legacy collection remains enabled."
            );
            return Ok(BootstrapOutcome::RemoteAlreadyCompletedWithoutLocalCheckpoint);
        }

        let snapshot_state = state_handle.snapshot();
        let subs: Vec<ChannelSubscriptionState> =
            snapshot_state.subscriptions.values().cloned().collect();
        let initial = capture_initial_snapshot(bot_id, &subs)?;
        let pending_json = serde_json::to_string(&initial)
            .map_err(|e| BotLogicError::Storage(format!("serialize bootstrap snapshot: {e}")))?;
        let snapshot_hash = sha256_lower(pending_json.as_bytes());
        let new_cp = BotDataApiBootstrapCheckpoint {
            format_version: 1,
            api_base_url: api_url.clone(),
            bot_id,
            bootstrap_id: Uuid::new_v4().hyphenated().to_string(),
            snapshot_hash,
            pending_snapshot_json: pending_json,
            phase: BotDataApiBootstrapPhase::Pending,
            created_at_utc: now_utc,
            registered_at_utc: None,
            activated_at_utc: None,
            submission_attempts: 0,
            last_submission_at_utc: None,
        };
        data_api_store.save_bootstrap(db_path, &new_cp).await?;
        checkpoint = Some(new_cp);
    }

    let Some(mut pending) = checkpoint else {
        return Ok(BootstrapOutcome::NotNeeded);
    };

    let frozen: DataApiInitialSnapshot = serde_json::from_str(&pending.pending_snapshot_json)
        .map_err(|e| {
            BotLogicError::Storage(format!("invalid initial registration checkpoint: {e}"))
        })?;
    if frozen.bot_id != bot_id {
        return Err(BotLogicError::DataApi {
            classification: "bootstrap_identity_mismatch".to_string(),
            status_code: None,
            retry_after_secs: None,
            message: "Frozen bootstrap snapshot bot_id does not match current bot_id.".to_string(),
        });
    }

    let request = DtekDataApiBootstrapRequest {
        bootstrap_id: pending.bootstrap_id.clone(),
        bot_id: frozen.bot_id,
        owners: frozen.owners,
    };

    let mut registered = match data_api.get_bootstrap().await {
        Ok(status) => status,
        Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
        Err(err) => {
            return Ok(BootstrapOutcome::Waiting {
                classification: extract_classification(&err),
                allow_updates: false,
            });
        }
    };

    if !registered.completed {
        pending.submission_attempts = pending.submission_attempts.saturating_add(1);
        pending.last_submission_at_utc = Some(now_utc);
        data_api_store.save_bootstrap(db_path, &pending).await?;

        match data_api.submit_bootstrap(&request).await {
            Ok(status) => registered = status,
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(BotLogicError::DataApi {
                classification,
                status_code: Some(400 | 401 | 403 | 409 | 413 | 422),
                ..
            }) => {
                let discarded = if pending.submission_attempts <= 1 {
                    data_api_store
                        .discard_rejected_bootstrap(db_path, &pending)
                        .await
                        .unwrap_or(false)
                } else {
                    false
                };
                warn!(
                    classification = %classification,
                    attempts = pending.submission_attempts,
                    discarded,
                    "Initial API registration was rejected; existing bot collection continues."
                );
                return Ok(BootstrapOutcome::Rejected {
                    classification,
                    allow_updates: discarded,
                });
            }
            Err(err) => {
                return Ok(BootstrapOutcome::Waiting {
                    classification: extract_classification(&err),
                    allow_updates: false,
                });
            }
        }
    }

    validate_bootstrap_snapshot(&registered, &request)?;

    let mut mappings = Vec::new();
    let (owners_count, addresses_count, bindings_count) = if let Some(res) = &registered.result {
        for owner in &res.owners {
            for address in &owner.subscriptions {
                let Some(user_sub_id) = address.user_subscription_id.filter(|&id| id > 0) else {
                    return Err(invalid_runtime_response(
                        "Missing user_subscription_id in validated bootstrap result.",
                    ));
                };
                for legacy_id in &address.external_ids {
                    mappings.push(BotDataApiBinding {
                        bot_id,
                        legacy_subscription_id: legacy_id.clone(),
                        telegram_user_id: owner.telegram_id,
                        user_subscription_id: user_sub_id,
                        address_id: address.address_id.clone(),
                        source_id: address.source_id.clone(),
                        settlement: address.settlement.clone(),
                        street: address.street.clone(),
                        building: address.building.clone(),
                        last_synchronized_at_utc: now_utc,
                        mapping_generation: String::new(),
                    });
                }
            }
        }
        (
            res.owners_count,
            res.personal_addresses_count,
            res.legacy_bindings_count,
        )
    } else {
        (0, 0, 0)
    };

    let pending = data_api_store
        .complete_bootstrap_registration(db_path, &pending, &mappings, now_utc)
        .await?;

    let saved_bindings = data_api_store.get_bindings(db_path, bot_id).await?;
    let mut routing = DataApiRoutingState {
        bot_id,
        checkpoint: Some(pending.clone()),
        saved_bindings: saved_bindings.clone(),
        ..DataApiRoutingState::default()
    };
    routing.operator_approvals = data_api_store
        .get_operator_approvals(db_path, &api_url, bot_id)
        .await?;
    routing.regional_activations = data_api_store
        .get_regional_activations(db_path, &api_url, bot_id)
        .await?;
    for saved_cutover in data_api_store
        .get_binding_cutovers(db_path, &api_url, bot_id)
        .await?
    {
        routing.remember_binding_cutover(saved_cutover);
    }

    state_handle.post(StateCommand::UpdateDataApiCache(Box::new(
        DataApiCacheUpdate {
            checkpoint: Some(pending),
            saved_bindings: Some(saved_bindings),
            operator_approvals: Some(routing.operator_approvals.clone()),
            ..DataApiCacheUpdate::default()
        },
    )))?;
    sync_routing_state_to_handle(&routing, state_handle)?;

    info!(
        owners = owners_count,
        addresses = addresses_count,
        bindings = bindings_count,
        "Initial bot registration completed; Telegram publication state preserved."
    );

    Ok(BootstrapOutcome::Ready {
        phase: BotDataApiBootstrapPhase::Registered,
        owners_count,
        addresses_count,
        bindings_count,
    })
}

fn validate_telegram_id(id: i64) -> BotResult<()> {
    if !(1..MAX_TELEGRAM_ID_EXCLUSIVE).contains(&id) {
        return Err(BotLogicError::InvalidInput(
            "Telegram ID must be positive and below 2^52.".to_string(),
        ));
    }
    Ok(())
}

fn key_fits(value: &str, max_utf16_len: usize, allow_blank: bool) -> bool {
    value.encode_utf16().count() <= max_utf16_len
        && (allow_blank || !value.trim().is_empty())
        && !value.chars().any(char::is_control)
}

fn parse_hyphenated_uuid(raw: &str) -> Option<Uuid> {
    if raw.len() != 36 {
        return None;
    }
    let parsed = Uuid::parse_str(raw).ok()?;
    (parsed.hyphenated().to_string().eq_ignore_ascii_case(raw)).then_some(parsed)
}

fn invalid_runtime_response(msg: &str) -> BotLogicError {
    BotLogicError::DataApi {
        classification: "invalid_response".to_string(),
        status_code: None,
        retry_after_secs: None,
        message: msg.to_string(),
    }
}

fn extract_classification(err: &BotLogicError) -> String {
    match err {
        BotLogicError::DataApi { classification, .. } => classification.clone(),
        _ => "connection_or_readiness".to_string(),
    }
}
