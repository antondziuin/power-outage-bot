//! Resolved-schedule 7-day retention pruning (`ResolvedScheduleRetentionHostedService.cs`).

use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};

use crate::error::{BotLogicError, BotResult};
use crate::ports::{BotPorts, BotRuntimeConfig};
use crate::publication::publish::paths_match_case_insensitive;

/// Retention window for resolved address schedule observations (7 days).
pub const RESOLVED_SCHEDULE_RETENTION_DAYS: i64 = 7;
/// Maximum pruning batches executed per retention tick.
pub const RETENTION_MAX_BATCHES_PER_TICK: usize = 10;
/// Pause between batches within a single retention tick (milliseconds).
pub const RETENTION_BATCH_PAUSE_MS: u64 = 25;
/// Minimum allowed batch size.
pub const RETENTION_MIN_BATCH_SIZE: usize = 1;
/// Maximum allowed batch size.
pub const RETENTION_MAX_BATCH_SIZE: usize = 2000;

/// Persistent cursor & adaptive batch size carried across retention ticks.
#[derive(Debug, Clone)]
pub struct ResolvedScheduleRetentionState {
    pub next_entry_id: i64,
    pub next_payload_hash: Option<String>,
    pub current_path: Option<PathBuf>,
    pub cycle_cutoff: Option<DateTime<Utc>>,
    pub adaptive_batch_size: usize,
}

impl Default for ResolvedScheduleRetentionState {
    fn default() -> Self {
        Self {
            next_entry_id: 0,
            next_payload_hash: None,
            current_path: None,
            cycle_cutoff: None,
            adaptive_batch_size: 500,
        }
    }
}

/// Summary outcome returned by [`run_resolved_schedule_retention_tick`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionTickOutcome {
    pub batches_executed: usize,
    pub deleted_rows: usize,
    pub deleted_payloads: usize,
    pub reached_end: bool,
    pub deferred: bool,
    pub adaptive_batch_size: usize,
}

/// Executes one 7-day resolved-schedule retention tick (`ResolvedScheduleRetentionHostedService.cs:22-54`).
///
/// - Guards `config.bot.enabled && config.bot.resolved_schedule_retention_enabled`.
/// - Guards `audit_db_path != state_db_path` (returns `Err(BotLogicError::Configuration)` if equal).
/// - Runs up to 10 batches per tick with 25ms pause between batches.
/// - Halves `adaptive_batch_size` (min 1) on `budget_exceeded`; grows by 10% (`max(1, size/10)`)
///   up to `configured_batch_size` (`1..=2000`) when smooth (`!budget_exceeded && !deferred`).
pub async fn run_resolved_schedule_retention_tick(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    retention_state: &mut ResolvedScheduleRetentionState,
    now_utc: DateTime<Utc>,
) -> BotResult<RetentionTickOutcome> {
    let mut outcome = RetentionTickOutcome {
        adaptive_batch_size: retention_state.adaptive_batch_size,
        ..RetentionTickOutcome::default()
    };

    if !config.bot.enabled || !config.bot.resolved_schedule_retention_enabled {
        return Ok(outcome);
    }

    let audit_path = config.resolved_schedules_db_path();
    let state_path = config.state_db_path();
    if paths_match_case_insensitive(&audit_path, &state_path) {
        return Err(BotLogicError::Configuration(
            "Audit history and bot state paths must be different.".into(),
        ));
    }

    if retention_state
        .current_path
        .as_deref()
        .is_none_or(|prev| !paths_match_case_insensitive(prev, &audit_path))
    {
        retention_state.current_path = Some(audit_path.clone());
        retention_state.next_entry_id = 0;
        retention_state.next_payload_hash = None;
        retention_state.cycle_cutoff = None;
    }

    let cutoff = *retention_state
        .cycle_cutoff
        .get_or_insert_with(|| now_utc - Duration::days(RESOLVED_SCHEDULE_RETENTION_DAYS));

    let configured_batch_size = config.bot.resolved_schedule_retention_batch_size.clamp(
        RETENTION_MIN_BATCH_SIZE as i32,
        RETENTION_MAX_BATCH_SIZE as i32,
    ) as usize;

    retention_state.adaptive_batch_size = retention_state
        .adaptive_batch_size
        .clamp(RETENTION_MIN_BATCH_SIZE, configured_batch_size);

    for batch_idx in 0..RETENTION_MAX_BATCHES_PER_TICK {
        let res = ports
            .ops_store
            .prune_resolved_schedule_history_batch(
                &audit_path,
                cutoff,
                retention_state.next_entry_id,
                retention_state.next_payload_hash.as_deref(),
                retention_state.adaptive_batch_size,
            )
            .await?;

        retention_state.next_entry_id = res.next_entry_id;
        retention_state.next_payload_hash = res.next_payload_hash;

        outcome.batches_executed += 1;
        outcome.deleted_rows += res.deleted_rows;
        outcome.deleted_payloads += res.deleted_payloads;
        outcome.reached_end = res.reached_end;
        outcome.deferred = res.deferred;

        if res.reached_end {
            retention_state.cycle_cutoff = None;
        }

        if res.budget_exceeded {
            retention_state.adaptive_batch_size =
                (retention_state.adaptive_batch_size / 2).max(RETENTION_MIN_BATCH_SIZE);
        } else if !res.deferred {
            let growth = (retention_state.adaptive_batch_size / 10).max(1);
            retention_state.adaptive_batch_size =
                (retention_state.adaptive_batch_size + growth).min(configured_batch_size);
        }

        outcome.adaptive_batch_size = retention_state.adaptive_batch_size;

        if res.reached_end || res.deferred {
            break;
        }

        if batch_idx + 1 < RETENTION_MAX_BATCHES_PER_TICK {
            tokio::time::sleep(std::time::Duration::from_millis(RETENTION_BATCH_PAUSE_MS)).await;
        }
    }

    Ok(outcome)
}
