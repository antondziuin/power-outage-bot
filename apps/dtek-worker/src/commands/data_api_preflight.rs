//! `--data-api-preflight` CLI mode: operator-only read-only GET comparison between a
//! copied bot-state database, a reviewed `migration-mapping.db`, and live DTEK Data API.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/DtekDataApiPreflightCommand.cs`.
//! Never starts Telegram, changes subscriptions, or writes bot state.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};

use dtek_bot_logic::error::BotLogicError;
use dtek_bot_logic::migration_planner::{
    read_migration_plan, row_number, row_text, DtekDataApiMigrationAddress,
};
use dtek_bot_logic::outage_text::{build_outage_info_change_key, extract_outage_info_change_key};
use dtek_bot_logic::ports::DataApiPort;
use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{DtekDataApiRegionSchedule, DtekDataApiSubscription};
use dtek_core::regions::source_id_for_region;
use dtek_net::{DtekDataApiScheduleAdapter, LookupAdapterOptions};

#[derive(Debug, Clone)]
struct MappingEntry {
    telegram_id: i64,
    personal_id: i64,
    snapshot_sha256: Option<String>,
}

struct MappingData {
    rows: HashMap<String, MappingEntry>,
    input_snapshots: HashSet<String>,
}

#[derive(Debug, Clone, Serialize)]
struct DayResult {
    day_key: String,
    day_epoch: i64,
    saved_schedule_hash: String,
    api_schedule_hash: String,
    has_api_schedule: bool,
    matches: bool,
}

#[derive(Debug, Clone, Serialize)]
struct BindingResult {
    legacy_subscription_id: String,
    telegram_id: i64,
    user_subscription_id: Option<i64>,
    source_id: Option<String>,
    old_group_key: Option<String>,
    group_key: Option<String>,
    status: String,
    issues: Vec<String>,
    warnings: Vec<String>,
    days: Vec<DayResult>,
}

#[derive(Debug, Clone, Serialize)]
struct PreflightReport {
    format_version: u32,
    read_only: bool,
    telegram_started: bool,
    subscription_writes_requested: bool,
    invisible_cutover_proven: bool,
    staging_bot_identity_proven: bool,
    observation_note: &'static str,
    observed_at_utc: DateTime<Utc>,
    state_snapshot_sha256: String,
    state_file_sha256: String,
    mapping_file_sha256: String,
    state_file_unchanged: bool,
    mapping_file_unchanged: bool,
    mapping_snapshot_verified: bool,
    ready: bool,
    ready_bindings: usize,
    retained_bindings: usize,
    blocked_bindings: usize,
    issues: Vec<String>,
    bindings: Vec<BindingResult>,
}

/// Runs `--data-api-preflight` using an injected Data API client factory.
pub async fn run_with_client_factory<F, C>(
    args: &[String],
    client_factory: F,
    credential: Option<String>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32
where
    F: Fn(&str, &str) -> Result<C, BotLogicError>,
    C: DataApiPort,
{
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = writeln!(
            stdout,
            "--data-api-preflight --state-database <copied-bot.db> --mapping-database <reviewed-migration-mapping.db> --base-url https://power-api.example.invalid --output-directory <new-private-directory>"
        );
        let _ = writeln!(
            stdout,
            "GET requests only. Credential: DTEK_DATA_API_SERVICE_TOKEN. Never starts Telegram, changes subscriptions or writes bot state."
        );
        return 0;
    }

    match run_inner(args, client_factory, credential, stdout).await {
        Ok(code) => code,
        Err(()) => {
            let _ = writeln!(
                stderr,
                "Preflight could not finish. Check explicit input copies, reviewed mapping, HTTPS URL, service credential and a new private output directory."
            );
            1
        }
    }
}

async fn run_inner<F, C>(
    args: &[String],
    client_factory: F,
    credential: Option<String>,
    stdout: &mut impl Write,
) -> Result<i32, ()>
where
    F: Fn(&str, &str) -> Result<C, BotLogicError>,
    C: DataApiPort,
{
    let opts = parse_args(args)?;
    let database = absolutize(Path::new(opts.get("--state-database").ok_or(())?))?;
    let mapping = absolutize(Path::new(opts.get("--mapping-database").ok_or(())?))?;
    let destination = absolutize(Path::new(opts.get("--output-directory").ok_or(())?))?;
    let base_url = opts.get("--base-url").ok_or(())?;

    if database == mapping || !mapping.exists() || destination.exists() {
        return Err(());
    }

    let plan = read_migration_plan(database.clone(), None)
        .await
        .map_err(|_| ())?;
    let mapping_hash = file_sha256_lower(mapping.clone()).await?;
    let mapping_data = read_mappings(mapping.clone()).await?;
    if mapping_hash != file_sha256_lower(mapping.clone()).await? {
        return Err(());
    }

    let cred = credential.filter(|s| !s.trim().is_empty()).ok_or(())?;
    let client = client_factory(base_url, &cred).map_err(|_| ())?;

    let mut report = PreflightReport {
        format_version: 1,
        read_only: true,
        telegram_started: false,
        subscription_writes_requested: false,
        invisible_cutover_proven: false,
        staging_bot_identity_proven: false,
        observation_note: "Saved bot state and API responses have different observation times. A ready result does not authorize publication or prove a future cutover will be invisible. Destination isolation and legacy modes need separate review.",
        observed_at_utc: Utc::now(),
        state_snapshot_sha256: plan.snapshot_sha256.clone(),
        state_file_sha256: plan.source_file_sha256.clone(),
        mapping_file_sha256: mapping_hash.clone(),
        state_file_unchanged: true,
        mapping_file_unchanged: true,
        mapping_snapshot_verified: mapping_data.input_snapshots.contains(&plan.snapshot_sha256),
        ready: false,
        ready_bindings: 0,
        retained_bindings: 0,
        blocked_bindings: 0,
        issues: Vec::new(),
        bindings: Vec::new(),
    };

    if !report.mapping_snapshot_verified {
        report
            .issues
            .push("mapping_source_snapshot_mismatch_or_unverified".to_string());
    }

    if let Some(source_states) = plan.tables.get("source_sync_regions") {
        for source_row in source_states {
            let raw = row_text(source_row, "state_json");
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(val) => {
                    if val
                        .get("pendingAlerts")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        report.issues.push("pending_source_alerts".to_string());
                    }
                    if val
                        .get("isUnavailable")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                    {
                        report.issues.push("pending_source_recovery".to_string());
                    }
                }
                Err(_) => report
                    .issues
                    .push("source_alert_state_unverifiable".to_string()),
            }
        }
    }

    let mut expected_by_id: HashMap<String, (i64, DtekDataApiMigrationAddress)> = HashMap::new();
    for owner in &plan.owners {
        for addr in &owner.addresses {
            for ext_id in &addr.external_ids {
                expected_by_id.insert(ext_id.clone(), (owner.telegram_id, addr.clone()));
            }
        }
    }
    let retained_ids: HashSet<String> = plan
        .retained_bindings
        .iter()
        .map(|r| r.legacy_subscription_id.clone())
        .collect();
    let mut local_issues: HashMap<String, Vec<String>> = HashMap::new();
    for issue in &plan.issues {
        local_issues
            .entry(issue.legacy_subscription_id.clone().unwrap_or_default())
            .or_default()
            .push(issue.code.clone());
    }

    let empty_rows = Vec::new();
    let day_rows = plan
        .tables
        .get("subscription_day_messages")
        .unwrap_or(&empty_rows);
    let subscriptions = plan.tables.get("subscriptions").unwrap_or(&empty_rows);

    let mut users_cache: HashMap<i64, Vec<DtekDataApiSubscription>> = HashMap::new();
    let mut regions_cache: HashMap<String, DtekDataApiRegionSchedule> = HashMap::new();

    for local in subscriptions {
        let id = row_text(local, "subscription_id");
        let mut result = BindingResult {
            legacy_subscription_id: id.clone(),
            telegram_id: row_number(local, "owner_user_id"),
            user_subscription_id: None,
            source_id: None,
            old_group_key: None,
            group_key: None,
            status: "blocked".to_string(),
            issues: Vec::new(),
            warnings: Vec::new(),
            days: Vec::new(),
        };

        let region_id = row_text(local, "region_id");
        let source_id = source_id_for_region(&region_id);
        if row_number(local, "enabled") == 0 || source_id.is_none() {
            result.status = "retained".to_string();
            result.warnings.push(if row_number(local, "enabled") == 0 {
                "locally_paused".to_string()
            } else {
                "retained_legacy_mode_not_verified".to_string()
            });
            report.bindings.push(result);
            continue;
        }
        let Some(source_id) = source_id else {
            report.bindings.push(result);
            continue;
        };

        if !row_text(local, "last_sync_error").trim().is_empty()
            || !row_text(local, "last_owner_notified_sync_error")
                .trim()
                .is_empty()
        {
            result.issues.push("pending_error_recovery".to_string());
        }

        if retained_ids.contains(&id) {
            result.source_id = Some(source_id.to_string());
            result.status = "retained".to_string();
            result
                .warnings
                .push("regional_mode_preserved_without_personal_subscription".to_string());
            match get_or_fetch_region(&client, &mut regions_cache, source_id).await {
                Ok(regional) => {
                    if regional.is_stale {
                        result.issues.push("regional_schedule_stale".to_string());
                    }
                    let selected_group = row_text(local, "manual_group_key");
                    let all_groups = row_number(local, "is_all_groups_subscription") != 0;
                    if !all_groups && selected_group.is_empty() {
                        result.issues.push("regional_group_unverified".to_string());
                    }
                    compare_days(
                        local,
                        &mut result,
                        day_rows,
                        &regional,
                        &selected_group,
                        None,
                        all_groups,
                    );
                }
                Err(cls) => result.issues.push(format!("api_{cls}")),
            }
            report.bindings.push(result);
            continue;
        }

        if let Some(li) = local_issues.get(&id) {
            result.issues.extend(li.iter().cloned());
        }
        let Some((expected_tg, expected_addr)) = expected_by_id.get(&id) else {
            result.issues.push("address_not_resolved".to_string());
            report.bindings.push(result);
            continue;
        };
        result.source_id = Some(expected_addr.source_id.clone());

        let Some(mapped) = mapping_data.rows.get(&id) else {
            result.issues.push("mapping_missing".to_string());
            report.bindings.push(result);
            continue;
        };
        if mapped.snapshot_sha256.as_deref() != Some(plan.snapshot_sha256.as_str()) {
            result
                .issues
                .push("mapping_snapshot_mismatch_or_unverified".to_string());
        }
        result.user_subscription_id = Some(mapped.personal_id);
        if mapped.telegram_id != *expected_tg || mapped.personal_id <= 0 {
            result.issues.push("mapping_owner_invalid".to_string());
            report.bindings.push(result);
            continue;
        }

        let fetch_res =
            fetch_user_subscriptions(&client, &mut users_cache, *expected_tg, &mut result).await;
        match fetch_res {
            Ok(user_rows) => {
                let matched = user_rows.iter().find(|item| item.id == mapped.personal_id);
                let Some(row) = matched else {
                    result
                        .issues
                        .push("canonical_subscription_missing".to_string());
                    finalize_binding(&mut result);
                    report.bindings.push(result);
                    continue;
                };
                if row.source_id != expected_addr.source_id
                    || row.settlement != expected_addr.settlement
                    || row.street != expected_addr.street
                    || row.building != expected_addr.building
                {
                    result.issues.push("canonical_address_mismatch".to_string());
                    finalize_binding(&mut result);
                    report.bindings.push(result);
                    continue;
                }
                if !row.enabled || !row.monitoring_active {
                    result
                        .issues
                        .push("canonical_subscription_paused".to_string());
                }
                if row.is_stale || row.state.is_none() {
                    result
                        .issues
                        .push("canonical_state_unavailable_or_stale".to_string());
                }

                match get_or_fetch_region(&client, &mut regions_cache, &row.source_id).await {
                    Ok(region) => {
                        evaluate_canonical_subscription_parity(
                            local,
                            row,
                            &region,
                            day_rows,
                            &mut result,
                        );
                    }
                    Err(cls) => result.issues.push(format!("api_{cls}")),
                }
            }
            Err(cls) => result.issues.push(format!("api_{cls}")),
        }

        finalize_binding(&mut result);
        report.bindings.push(result);
    }

    if let Some(global) = local_issues.get("") {
        report.issues.extend(global.iter().cloned());
    }
    report.ready = report.issues.is_empty() && report.bindings.iter().all(|b| b.issues.is_empty());
    report.ready_bindings = report
        .bindings
        .iter()
        .filter(|b| b.status == "ready")
        .count();
    report.retained_bindings = report
        .bindings
        .iter()
        .filter(|b| b.status == "retained")
        .count();
    report.blocked_bindings = report
        .bindings
        .iter()
        .filter(|b| !b.issues.is_empty())
        .count();

    report.state_file_unchanged = plan.source_file_sha256 == file_sha256_lower(database).await?;
    report.mapping_file_unchanged = mapping_hash == file_sha256_lower(mapping).await?;
    if !report.state_file_unchanged || !report.mapping_file_unchanged {
        report.ready = false;
        report
            .issues
            .push("input_changed_during_preflight".to_string());
    }

    tokio::fs::create_dir_all(&destination)
        .await
        .map_err(|_| ())?;
    let report_bytes = serde_json::to_vec_pretty(&report).map_err(|_| ())?;
    tokio::fs::write(destination.join("preflight-report.json"), report_bytes)
        .await
        .map_err(|_| ())?;

    let _ = writeln!(
        stdout,
        "Read-only preflight: {} ready, {} blocked, {} retained. No Telegram or subscription changes were requested. Inspect the private report before enabling anything.",
        report.ready_bindings, report.blocked_bindings, report.retained_bindings
    );
    Ok(if report.ready { 0 } else { 2 })
}

fn finalize_binding(result: &mut BindingResult) {
    let mut seen = HashSet::new();
    result.issues.retain(|i| seen.insert(i.clone()));
    result.status = if result.issues.is_empty() {
        "ready".to_string()
    } else {
        "blocked".to_string()
    };
}

async fn get_or_fetch_region<C: DataApiPort>(
    client: &C,
    cache: &mut HashMap<String, DtekDataApiRegionSchedule>,
    source_id: &str,
) -> Result<DtekDataApiRegionSchedule, String> {
    if let Some(existing) = cache.get(source_id) {
        return Ok(existing.clone());
    }
    let fetched = client.get_region(source_id).await.map_err(api_cls)?;
    cache.insert(source_id.to_string(), fetched.clone());
    Ok(fetched)
}

async fn fetch_user_subscriptions<C: DataApiPort>(
    client: &C,
    cache: &mut HashMap<i64, Vec<DtekDataApiSubscription>>,
    telegram_id: i64,
    result: &mut BindingResult,
) -> Result<Vec<DtekDataApiSubscription>, String> {
    if let Some(existing) = cache.get(&telegram_id) {
        return Ok(existing.clone());
    }
    let mut all = Vec::new();
    let mut offset = 0_i32;
    loop {
        let page = client
            .get_subscriptions(telegram_id, offset, 100)
            .await
            .map_err(api_cls)?;
        if !page.user.enabled {
            result.issues.push("canonical_user_disabled".to_string());
        }
        all.extend(page.subscriptions);
        let Some(next) = page.next_offset else {
            break;
        };
        if next > 100_000 || next <= offset {
            return Err("invalid_pagination".to_string());
        }
        offset = next;
    }
    cache.insert(telegram_id, all.clone());
    Ok(all)
}

fn api_cls(err: BotLogicError) -> String {
    match err {
        BotLogicError::DataApi { classification, .. } => classification,
        other => other.kind_name().to_string(),
    }
}

fn evaluate_canonical_subscription_parity(
    local: &BTreeMap<String, serde_json::Value>,
    row: &DtekDataApiSubscription,
    region: &DtekDataApiRegionSchedule,
    day_rows: &[BTreeMap<String, serde_json::Value>],
    result: &mut BindingResult,
) {
    if region.is_stale {
        result.issues.push("regional_schedule_stale".to_string());
    }
    let manual = row_text(local, "manual_group_key");
    if manual.is_empty()
        && row
            .state
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|s| s.get("outage"))
            .and_then(serde_json::Value::as_object)
            .is_some_and(|outage| {
                outage
                    .get("sub_type")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|st| st.trim().is_empty())
            })
        && !row
            .telegram_compat
            .as_ref()
            .is_some_and(|compat| compat.version == 1 && compat.verified)
    {
        result
            .issues
            .push("telegram_outage_compat_unverified".to_string());
    }

    let old_group = row_text(local, "group_key");
    let lookup = DtekDataApiScheduleAdapter::to_legacy_lookup(
        row,
        LookupAdapterOptions {
            preferred_group_key: Some(&old_group),
            ..LookupAdapterOptions::default()
        },
    );

    if !manual.is_empty() {
        result
            .warnings
            .push("manual_group_override_retained".to_string());
    } else if !lookup.success {
        let count = count_distinct_line_groups(row.state.as_ref());
        result.issues.push(if count > 1 {
            "multiple_power_groups".to_string()
        } else {
            "canonical_state_not_applicable".to_string()
        });
    }

    let resolved_group = if !manual.is_empty() {
        Some(manual.clone())
    } else {
        lookup.group_key.clone()
    };
    result.old_group_key = Some(old_group.clone());
    result.group_key = resolved_group.clone();

    if manual.is_empty()
        && !resolved_group
            .as_deref()
            .unwrap_or("")
            .eq_ignore_ascii_case(&old_group)
    {
        result.issues.push("group_changed".to_string());
    }

    if manual.is_empty() && lookup.success {
        let old_key = {
            let raw = row_text(local, "last_outage_info_change_key");
            if raw.is_empty() {
                extract_outage_info_change_key(Some(&row_text(local, "last_outage_info_text")))
                    .unwrap_or_default()
            } else {
                raw
            }
        };
        let new_key = build_outage_info_change_key(
            lookup.outage_sub_type.as_deref(),
            lookup.outage_end_date.as_deref(),
        )
        .unwrap_or_default();
        if old_key != new_key {
            result
                .issues
                .push("outage_meaningful_key_changed_or_unverified".to_string());
        }
    }

    if let Some(gk) = resolved_group.as_deref().filter(|s| !s.trim().is_empty()) {
        compare_days(
            local,
            result,
            day_rows,
            region,
            gk,
            lookup.outage_info.as_deref(),
            false,
        );
    }
}

fn count_distinct_line_groups(state: Option<&serde_json::Value>) -> usize {
    let Some(lines) = state
        .and_then(serde_json::Value::as_object)
        .and_then(|o| o.get("lines"))
        .and_then(serde_json::Value::as_array)
    else {
        return 0;
    };
    let distinct: HashSet<&str> = lines
        .iter()
        .filter_map(|l| l.get("group").and_then(serde_json::Value::as_str))
        .filter(|g| !g.is_empty())
        .collect();
    distinct.len()
}

fn compare_days(
    local: &BTreeMap<String, serde_json::Value>,
    result: &mut BindingResult,
    day_rows: &[BTreeMap<String, serde_json::Value>],
    region: &DtekDataApiRegionSchedule,
    group_key: &str,
    outage_info: Option<&str>,
    all_groups: bool,
) {
    let schedule = serde_json::json!({
        "fact": region.fact,
        "preset": region.preset,
    });
    let saved_days: Vec<&BTreeMap<String, serde_json::Value>> = day_rows
        .iter()
        .filter(|row| row_text(row, "subscription_id") == result.legacy_subscription_id)
        .collect();
    if saved_days.is_empty() {
        result
            .issues
            .push("publication_baseline_missing".to_string());
    }

    let address_label = row_text(local, "address_label");
    let group_label = row_text(local, "group_label");
    let build_caption = |epoch: i64| {
        if all_groups {
            ScheduleCaptionBuilder::build_all_groups(
                &schedule,
                epoch,
                None,
                &address_label,
                chrono_tz::UTC,
                None,
            )
        } else {
            ScheduleCaptionBuilder::build(
                &schedule,
                group_key,
                epoch,
                None,
                &address_label,
                Some(&group_label),
                outage_info,
                chrono_tz::UTC,
                None,
            )
        }
    };

    for day in &saved_days {
        let epoch = row_number(day, "day_epoch");
        if epoch <= 0 {
            result.issues.push("saved_day_invalid".to_string());
            continue;
        }
        let caption = build_caption(epoch);
        let saved_hash = row_text(day, "notification_hash");
        let hash_matches = !saved_hash.is_empty()
            && (saved_hash == caption.schedule_signature
                || saved_hash == caption.legacy_schedule_signature);
        let saved_summary = row_text(day, "schedule_slots_summary");
        let summary_matches = !all_groups
            && !saved_summary.trim().is_empty()
            && saved_summary.trim() == caption.schedule_slots_summary.trim();
        let matches = caption.has_schedule_data && (hash_matches || summary_matches);
        result.days.push(DayResult {
            day_key: row_text(day, "day_key"),
            day_epoch: epoch,
            saved_schedule_hash: saved_hash,
            api_schedule_hash: caption.schedule_signature,
            has_api_schedule: caption.has_schedule_data,
            matches,
        });
        if !matches {
            result.issues.push(if caption.has_schedule_data {
                "schedule_changed_or_unverified".to_string()
            } else {
                "saved_day_not_in_api".to_string()
            });
        }
        if !row_text(day, "pending_publish_operation_key")
            .trim()
            .is_empty()
            || !row_text(day, "pending_publish_registered_at_utc")
                .trim()
                .is_empty()
        {
            result
                .issues
                .push("publication_pending_confirmation".to_string());
        }
    }

    if let Some(fact_days) = region
        .fact
        .get("data")
        .and_then(serde_json::Value::as_object)
    {
        for day_key in fact_days.keys() {
            if let Ok(epoch) = day_key.parse::<i64>() {
                let already_saved = saved_days
                    .iter()
                    .any(|d| row_number(d, "day_epoch") == epoch);
                if !already_saved && build_caption(epoch).has_schedule_data {
                    result
                        .issues
                        .push("available_day_publication_baseline_missing".to_string());
                }
            }
        }
    }
}

fn parse_args(args: &[String]) -> Result<HashMap<String, String>, ()> {
    let mut result = HashMap::new();
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg.eq_ignore_ascii_case("--data-api-preflight") {
            idx += 1;
            continue;
        }
        if !matches!(
            arg.as_str(),
            "--state-database" | "--mapping-database" | "--base-url" | "--output-directory"
        ) {
            return Err(());
        }
        idx += 1;
        let val = args.get(idx).ok_or(())?;
        if result.insert(arg.clone(), val.clone()).is_some() {
            return Err(());
        }
        idx += 1;
    }
    if result.len() != 4 {
        return Err(());
    }
    let parsed = url::Url::parse(result.get("--base-url").ok_or(())?).map_err(|_| ())?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(());
    }
    Ok(result)
}

async fn read_mappings(path: PathBuf) -> Result<MappingData, ()> {
    tokio::task::spawn_blocking(move || -> Result<MappingData, ()> {
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| ())?;
        let has_inputs: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='migration_inputs');",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        let mut input_snapshots = HashSet::new();
        if has_inputs {
            let mut stmt = conn
                .prepare("SELECT snapshot_sha256 FROM migration_inputs;")
                .map_err(|_| ())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| ())?;
            for r in rows {
                input_snapshots.insert(r.map_err(|_| ())?);
            }
        }
        let mut has_fp = false;
        {
            let mut stmt = conn
                .prepare("PRAGMA table_info(subscription_mapping);")
                .map_err(|_| ())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|_| ())?;
            for col in rows {
                if col.map_err(|_| ())? == "input_fingerprint" {
                    has_fp = true;
                }
            }
        }
        let sql = if has_inputs && has_fp {
            "SELECT m.legacy_subscription_id, m.telegram_id, m.user_subscription_id, i.snapshot_sha256 FROM subscription_mapping m LEFT JOIN migration_inputs i ON i.input_fingerprint = m.input_fingerprint;"
        } else {
            "SELECT legacy_subscription_id, telegram_id, user_subscription_id, NULL FROM subscription_mapping;"
        };
        let mut stmt = conn.prepare(sql).map_err(|_| ())?;
        let mut out = HashMap::new();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    MappingEntry {
                        telegram_id: row.get(1)?,
                        personal_id: row.get(2)?,
                        snapshot_sha256: row.get(3)?,
                    },
                ))
            })
            .map_err(|_| ())?;
        for item in rows {
            let (k, v) = item.map_err(|_| ())?;
            out.insert(k, v);
        }
        Ok(MappingData {
            rows: out,
            input_snapshots,
        })
    })
    .await
    .map_err(|_| ())?
}

async fn file_sha256_lower(path: PathBuf) -> Result<String, ()> {
    let bytes = tokio::fs::read(&path).await.map_err(|_| ())?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

fn absolutize(path: &Path) -> Result<PathBuf, ()> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|_| ())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use dtek_bot_logic::test_doubles::MockDataApiPort;
    use dtek_core::models::data_api::DtekDataApiTelegramCompat;
    use serde_json::json;

    #[tokio::test]
    async fn help_prints_usage_and_exits_zero() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_client_factory(
            &["--data-api-preflight".into(), "--help".into()],
            |_, _| Ok(MockDataApiPort::default()),
            None,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("GET requests only"));
    }

    #[test]
    fn parity_uses_canonical_adapter_end_text_compat_and_multiple_groups() {
        let mut local = BTreeMap::new();
        local.insert("group_key".into(), json!("GPV1.2"));
        local.insert("address_label".into(), json!("вул. Хрещатик, 1"));
        local.insert("group_label".into(), json!("1.2"));
        let expected_outage_key =
            build_outage_info_change_key(Some("Аварійне відключення"), Some("09.11.2026 18:00"))
                .unwrap();
        local.insert(
            "last_outage_info_change_key".into(),
            json!(expected_outage_key),
        );

        let region = DtekDataApiRegionSchedule {
            source_id: "dtek-kem".into(),
            is_stale: false,
            fact: json!({ "data": {} }),
            preset: json!({}),
            ..DtekDataApiRegionSchedule::default()
        };

        // 1. Canonical `outage.end_text` + 2 lines sharing GPV1.2 -> group & outage key match!
        let sub_ok = DtekDataApiSubscription {
            id: 10,
            source_id: "dtek-kem".into(),
            settlement: String::new(),
            street: "вул. Хрещатик".into(),
            building: "1".into(),
            enabled: true,
            monitoring_active: true,
            state: Some(json!({
                "address": {
                    "source_id": "dtek-kem",
                    "settlement": "",
                    "street": "вул. Хрещатик",
                    "building": "1"
                },
                "address_available": true,
                "schedule_applicable": true,
                "schedule_status": { "availability": "available" },
                "lines": [
                    { "id": "l1", "group": "GPV1.2" },
                    { "id": "l2", "group": "GPV1.2" }
                ],
                "outage": {
                    "active": true,
                    "sub_type": "Аварійне відключення",
                    "end_text": "09.11.2026 18:00"
                }
            })),
            telegram_compat: Some(DtekDataApiTelegramCompat {
                version: 1,
                verified: true,
                outage_type: None,
            }),
            ..DtekDataApiSubscription::default()
        };

        let mut res_ok = BindingResult {
            legacy_subscription_id: "Sub1".into(),
            status: String::new(),
            telegram_id: 42,
            user_subscription_id: Some(10),
            source_id: None,
            old_group_key: None,
            group_key: None,
            issues: Vec::new(),
            warnings: Vec::new(),
            days: Vec::new(),
        };
        evaluate_canonical_subscription_parity(&local, &sub_ok, &region, &[], &mut res_ok);
        assert_eq!(res_ok.group_key.as_deref(), Some("GPV1.2"));
        assert!(
            !res_ok
                .issues
                .contains(&"outage_meaningful_key_changed_or_unverified".to_string()),
            "issues: {:?}",
            res_ok.issues
        );
        assert!(!res_ok.issues.contains(&"group_changed".to_string()));

        // 2. Empty sub_type without telegram_compat + 2 distinct unpreferred groups -> flags both!
        let mut local_other = local.clone();
        local_other.insert("group_key".into(), json!("GPV9.9"));
        let sub_multi = DtekDataApiSubscription {
            state: Some(json!({
                "address": {
                    "source_id": "dtek-kem",
                    "settlement": "",
                    "street": "вул. Хрещатик",
                    "building": "1"
                },
                "address_available": true,
                "schedule_applicable": true,
                "schedule_status": { "availability": "available" },
                "lines": [
                    { "id": "l1", "group": "GPV1.1" },
                    { "id": "l2", "group": "GPV2.2" }
                ],
                "outage": {
                    "active": false
                }
            })),
            telegram_compat: None,
            ..sub_ok
        };
        let mut res_multi = BindingResult {
            legacy_subscription_id: "Sub1".into(),
            status: String::new(),
            telegram_id: 42,
            user_subscription_id: Some(10),
            source_id: None,
            old_group_key: None,
            group_key: None,
            issues: Vec::new(),
            warnings: Vec::new(),
            days: Vec::new(),
        };
        evaluate_canonical_subscription_parity(
            &local_other,
            &sub_multi,
            &region,
            &[],
            &mut res_multi,
        );
        assert!(res_multi
            .issues
            .contains(&"telegram_outage_compat_unverified".to_string()));
        assert!(res_multi
            .issues
            .contains(&"multiple_power_groups".to_string()));
    }
}
