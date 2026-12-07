//! `--data-api-approve-legacy-errors` CLI mode: explicit operator approval of regional
//! publications whose legacy collector left source errors, allowing cutover to Data API.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/DtekDataApiOperatorApprovalCommand.cs`.
//! Never calls Telegram.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use dtek_bot_logic::error::BotLogicError;
use dtek_bot_logic::fingerprints::{
    data_api_publication_config_fingerprint, operator_approval_publication_id,
};
use dtek_bot_logic::outage_text::is_source_sync_error;
use dtek_bot_logic::ports::{BotStateStorePort, DataApiPort, DataApiStateStorePort};
use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    BotDataApiBootstrapPhase, ChannelSubscriptionState, DtekDataApiRegionSchedule,
};
use dtek_core::regions::source_id_for_region;

/// Default canonical DTEK Data API origin.
pub const DEFAULT_API_BASE_URL: &str = "https://power-api.example.invalid";

/// Checks whether a subscription has ONLY legacy source errors (`HasOnlyLegacySourceErrors`).
#[must_use]
pub fn has_only_legacy_source_errors(row: &ChannelSubscriptionState) -> bool {
    let sync_err = row.last_sync_error.as_deref();
    let notified_err = row.last_owner_notified_sync_error.as_deref();
    (is_source_sync_error(sync_err) || is_source_sync_error(notified_err))
        && (sync_err.is_none_or(|s| s.trim().is_empty()) || is_source_sync_error(sync_err))
        && (notified_err.is_none_or(|s| s.trim().is_empty()) || is_source_sync_error(notified_err))
}

/// Checks whether a regional subscription qualifies as a legacy-error approval candidate.
#[must_use]
pub fn is_approval_candidate(row: &ChannelSubscriptionState) -> bool {
    row.enabled
        && source_id_for_region(&row.region_id).is_some()
        && (row.is_all_groups_subscription
            || row.house.trim().is_empty()
            || (row.street.trim().is_empty() && row.city.trim().is_empty()))
        && (row.is_all_groups_subscription
            || row
                .manual_group_key
                .as_deref()
                .is_some_and(|g| !g.trim().is_empty()))
        && has_only_legacy_source_errors(row)
        && row.day_messages.values().all(|day| {
            day.pending_publish_operation_key
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
                && day.pending_publish_registered_at_utc.is_none()
        })
}

/// Validates that a fresh Data API regional schedule covers today and any published tomorrow.
pub fn validate_region_schedule(
    row: &ChannelSubscriptionState,
    region: &DtekDataApiRegionSchedule,
    tz: Tz,
    now_utc: DateTime<Utc>,
    allow_empty_schedule: bool,
) -> Result<(), &'static str> {
    if Some(region.source_id.as_str()) != source_id_for_region(&row.region_id) || region.is_stale {
        return Err("Fresh matching API region required.");
    }
    let today = now_utc.with_timezone(&tz).date_naive();
    if allow_empty_schedule && has_empty_schedule(region) {
        if let Some(today_epoch) = region.fact.get("today").and_then(serde_json::Value::as_i64) {
            if let Some(dt) = DateTime::<Utc>::from_timestamp(today_epoch, 0) {
                if dt.with_timezone(&tz).date_naive() == today {
                    return Ok(());
                }
            }
        }
    }

    let schedule = serde_json::json!({
        "fact": region.fact,
        "preset": region.preset,
    });
    let data = region
        .fact
        .get("data")
        .and_then(serde_json::Value::as_object)
        .ok_or("API schedule missing fact.data.")?;

    let mut current = Vec::new();
    for key in data.keys() {
        if let Ok(epoch) = key.parse::<i64>() {
            if epoch > 0 {
                if let Some(dt) = DateTime::<Utc>::from_timestamp(epoch, 0) {
                    if dt.with_timezone(&tz).date_naive() == today {
                        current.push(epoch);
                    }
                }
            }
        }
    }
    if current.len() != 1 {
        return Err("API schedule for today required.");
    }

    let tomorrow = today.succ_opt();
    let mut expected = current;
    for day in row.day_messages.values() {
        if let Some(dt) = DateTime::<Utc>::from_timestamp(day.day_epoch, 0) {
            if tomorrow.is_some_and(|tmr| dt.with_timezone(&tz).date_naive() == tmr)
                && !expected.contains(&day.day_epoch)
            {
                expected.push(day.day_epoch);
            }
        }
    }

    for epoch in expected {
        let caption = if row.is_all_groups_subscription {
            ScheduleCaptionBuilder::build_all_groups(&schedule, epoch, None, "", tz, None)
        } else {
            let gk = row.manual_group_key.as_deref().unwrap_or("");
            ScheduleCaptionBuilder::build(
                &schedule,
                gk,
                epoch,
                None,
                "",
                row.group_label.as_deref(),
                None,
                tz,
                None,
            )
        };
        if !caption.has_schedule_data {
            return Err("API schedule does not cover the publication.");
        }
    }
    Ok(())
}

fn has_empty_schedule(region: &DtekDataApiRegionSchedule) -> bool {
    match region.fact.get("data") {
        Some(serde_json::Value::Object(map)) => map.is_empty(),
        Some(serde_json::Value::Array(arr)) => arr.is_empty(),
        _ => false,
    }
}

/// Runs `--data-api-approve-legacy-errors` against injected stores and Data API factory.
pub async fn run_with_ports<F>(
    args: &[String],
    client_factory: F,
    state_store: &dyn BotStateStorePort,
    data_api_store: &dyn DataApiStateStorePort,
    credential: Option<String>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32
where
    F: Fn(&str, &str) -> Result<std::sync::Arc<dyn DataApiPort>, BotLogicError>,
{
    match run_inner(
        args,
        client_factory,
        state_store,
        data_api_store,
        credential,
        stdout,
    )
    .await
    {
        Ok(code) => code,
        Err((step, kind)) => {
            let _ = writeln!(
                stderr,
                "Operator approval failed at {step} ({kind}). No Telegram calls were made."
            );
            1
        }
    }
}

async fn run_inner<F>(
    args: &[String],
    client_factory: F,
    state_store: &dyn BotStateStorePort,
    data_api_store: &dyn DataApiStateStorePort,
    credential: Option<String>,
    stdout: &mut impl Write,
) -> Result<i32, (&'static str, &'static str)>
where
    F: Fn(&str, &str) -> Result<std::sync::Arc<dyn DataApiPort>, BotLogicError>,
{
    let mut values: HashMap<String, String> = HashMap::new();
    let mut apply = false;
    let mut allow_empty_schedule = false;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--data-api-approve-legacy-errors" => i += 1,
            "--apply" => {
                apply = true;
                i += 1;
            }
            "--allow-empty-schedule" => {
                allow_empty_schedule = true;
                i += 1;
            }
            "--state-database" | "--bot-id" | "--approvals" => {
                let key = arg.clone();
                i += 1;
                let val = args
                    .get(i)
                    .ok_or(("arguments", "ArgumentException"))?
                    .clone();
                if values.insert(key, val).is_some() {
                    return Err(("arguments", "ArgumentException"));
                }
                i += 1;
            }
            _ => return Err(("arguments", "ArgumentException")),
        }
    }

    let db_raw = values
        .get("--state-database")
        .ok_or(("arguments", "ArgumentException"))?;
    let database = absolutize(Path::new(db_raw)).map_err(|_| ("arguments", "ArgumentException"))?;
    if !database.exists() {
        return Err(("arguments", "ArgumentException"));
    }
    let bot_id: i64 = values
        .get("--bot-id")
        .ok_or(("arguments", "ArgumentException"))?
        .parse()
        .map_err(|_| ("arguments", "FormatException"))?;
    let cred = credential
        .filter(|s| !s.trim().is_empty())
        .ok_or(("arguments", "ArgumentException"))?;

    let checkpoint = data_api_store
        .get_bootstrap(&database, DEFAULT_API_BASE_URL, bot_id)
        .await
        .map_err(|e| ("local_registration", e.kind_name()))?
        .filter(|cp| cp.phase != BotDataApiBootstrapPhase::Pending)
        .ok_or(("local_registration", "InvalidOperationException"))?;

    let client = client_factory(DEFAULT_API_BASE_URL, &cred)
        .map_err(|e| ("api_registration", e.kind_name()))?;
    let remote = client
        .get_bootstrap()
        .await
        .map_err(|e| ("api_registration", e.kind_name()))?;
    if !remote.completed
        || remote.bot_id != Some(bot_id)
        || remote.bootstrap_id.as_deref() != Some(checkpoint.bootstrap_id.as_str())
    {
        return Err(("api_registration", "InvalidOperationException"));
    }

    let state = state_store
        .try_load_state(&database)
        .await
        .map_err(|e| ("local_state", e.kind_name()))?
        .ok_or(("local_state", "InvalidOperationException"))?;
    let saved = data_api_store
        .get_operator_approvals(&database, DEFAULT_API_BASE_URL, bot_id)
        .await
        .map_err(|e| ("local_state", e.kind_name()))?;

    let mut candidates: Vec<&ChannelSubscriptionState> = state
        .subscriptions
        .values()
        .filter(|row| {
            is_approval_candidate(row)
                && checkpoint.phase != BotDataApiBootstrapPhase::Active
                && checkpoint
                    .registered_at_utc
                    .is_some_and(|reg| row.created_at_utc < reg)
                && saved.get(&row.subscription_id).map(String::as_str)
                    != Some(config_fingerprint(row).as_str())
        })
        .collect();
    candidates.sort_by(|a, b| a.subscription_id.cmp(&b.subscription_id));

    let mut requested: HashMap<String, String> = HashMap::new();
    if apply {
        let list = values
            .get("--approvals")
            .ok_or(("approval_selection", "ArgumentException"))?;
        for item in list.split(',') {
            let parts: Vec<&str> = item.split(':').collect();
            let valid_chars = item.bytes().all(|b| b == b':' || b.is_ascii_hexdigit());
            let [first, second] = parts.as_slice() else {
                return Err(("approval_selection", "ArgumentException"));
            };
            if first.len() != 16 || second.len() != 64 || !valid_chars {
                return Err(("approval_selection", "ArgumentException"));
            }
            if requested
                .insert((*first).to_string(), (*second).to_string())
                .is_some()
            {
                return Err(("approval_selection", "ArgumentException"));
            }
        }
        if requested.is_empty() || requested.len() > 10 {
            return Err(("approval_selection", "ArgumentException"));
        }
        let matching_count = candidates
            .iter()
            .filter(|row| {
                requested.contains_key(&operator_approval_publication_id(&row.subscription_id))
            })
            .count();
        if matching_count != requested.len() {
            return Err(("approval_selection", "InvalidOperationException"));
        }
    }

    let mut approvals: HashMap<String, String> = HashMap::new();
    let tz = dtek_core::time::KYIV_TZ;
    for row in &candidates {
        let pub_id = operator_approval_publication_id(&row.subscription_id);
        if apply && !requested.contains_key(&pub_id) {
            continue;
        }
        let fp = config_fingerprint(row);
        let Some(src) = source_id_for_region(&row.region_id) else {
            continue;
        };
        let mut failure: Option<&'static str> = None;
        let mut waiting_for_schedule = false;
        match client.get_region(src).await {
            Ok(region) => {
                if validate_region_schedule(row, &region, tz, Utc::now(), allow_empty_schedule)
                    .is_err()
                {
                    failure = Some("schedule_not_ready");
                } else {
                    waiting_for_schedule = has_empty_schedule(&region);
                }
            }
            Err(BotLogicError::DataApi { .. }) => failure = Some("api_unavailable"),
            Err(_) => failure = Some("schedule_not_ready"),
        }

        if let Ok(line) = serde_json::to_string(&serde_json::json!({
            "publication": pub_id,
            "fingerprint": fp,
            "region": row.region_id,
            "mode": if row.is_all_groups_subscription { "all_groups" } else { "manual_group" },
            "ready_for_approval": failure.is_none(),
            "waiting_for_schedule": waiting_for_schedule,
            "failure": failure,
        })) {
            let _ = writeln!(stdout, "{line}");
        }

        if apply
            && (failure.is_some()
                || requested.get(&pub_id).map(String::as_str) != Some(fp.as_str()))
        {
            return Err(("schedule_validation", "InvalidOperationException"));
        }
        if failure.is_none() {
            approvals.insert(row.subscription_id.clone(), fp);
        }
    }

    if apply {
        if approvals.len() != requested.len() {
            return Err(("schedule_validation", "InvalidOperationException"));
        }
        data_api_store
            .save_operator_approvals(&database, DEFAULT_API_BASE_URL, bot_id, &approvals)
            .await
            .map_err(|e| ("save_approvals", e.kind_name()))?;
        let _ = writeln!(stdout, "Operator approvals saved: {}.", approvals.len());
    } else {
        let _ = writeln!(
            stdout,
            "Preview complete: candidates={} eligible={}.",
            candidates.len(),
            approvals.len()
        );
    }

    Ok(0)
}

fn config_fingerprint(row: &ChannelSubscriptionState) -> String {
    data_api_publication_config_fingerprint(
        &row.subscription_id,
        row.owner_user_id,
        &row.region_id,
        &row.city,
        &row.street,
        &row.house,
        row.manual_group_key.as_deref(),
        row.is_all_groups_subscription,
    )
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
mod tests {
    use super::*;
    use dtek_bot_logic::test_doubles::MockBotHarness;
    use dtek_core::models::{
        BotDataApiBootstrapCheckpoint, BotPersistentState, DtekDataApiBootstrapStatus,
    };
    use tempfile::TempDir;

    #[tokio::test]
    async fn preview_identifies_candidate_and_prints_json() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("state.db");
        std::fs::write(&db, b"placeholder").unwrap();

        let harness = MockBotHarness::new();
        let now = Utc::now();
        let sub = ChannelSubscriptionState {
            subscription_id: "S0001".into(),
            owner_user_id: 42,
            region_id: "kyiv".into(),
            manual_group_key: Some("GPV1.1".into()),
            enabled: true,
            last_sync_error: Some("source-unavailable: timeout".into()),
            created_at_utc: now - chrono::Duration::hours(2),
            ..ChannelSubscriptionState::default()
        };

        let mut state = BotPersistentState::default();
        state.subscriptions.insert("S0001".into(), sub);
        *harness.state_store.state.lock() = Some(state);

        *harness.data_api_store.checkpoint.lock() = Some(BotDataApiBootstrapCheckpoint {
            api_base_url: DEFAULT_API_BASE_URL.into(),
            bot_id: 999,
            bootstrap_id: "boot-1".into(),
            phase: BotDataApiBootstrapPhase::Registered,
            registered_at_utc: Some(now - chrono::Duration::hours(1)),
            ..BotDataApiBootstrapCheckpoint::default()
        });

        let api = std::sync::Arc::clone(&harness.data_api);
        *api.bootstrap_status.lock() = DtekDataApiBootstrapStatus {
            completed: true,
            bot_id: Some(999),
            bootstrap_id: Some("boot-1".into()),
            result: None,
        };
        let today_epoch = dtek_core::time::local_day_epoch(
            now.with_timezone(&dtek_core::time::KYIV_TZ).date_naive(),
            dtek_core::time::KYIV_TZ,
        );
        api.regions.lock().insert(
            "dtek-kyiv".into(),
            DtekDataApiRegionSchedule {
                source_id: "dtek-kyiv".into(),
                is_stale: false,
                fact: serde_json::json!({ "today": today_epoch, "data": {} }),
                preset: serde_json::json!({}),
                ..DtekDataApiRegionSchedule::default()
            },
        );

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_ports(
            &[
                "--data-api-approve-legacy-errors".into(),
                "--state-database".into(),
                db.to_string_lossy().into_owned(),
                "--bot-id".into(),
                "999".into(),
                "--allow-empty-schedule".into(),
            ],
            |_, _| Ok(std::sync::Arc::clone(&api) as std::sync::Arc<dyn DataApiPort>),
            harness.state_store.as_ref(),
            harness.data_api_store.as_ref(),
            Some("dtek_service_test".into()),
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let output = String::from_utf8_lossy(&out);
        assert!(output.contains("Preview complete: candidates=1 eligible=1."));
    }
}
