//! Canonical Telegram recipient block/unblock status delivery worker.
//!
//! Ported from `BotDataApiStatusWorker.cs`. Delivers transitions serially (never overlapping),
//! guards against non-canonical/staging bots, and enforces exponential retry backoff plus
//! bot-wide cooldown on HTTP 429 rate limits.

use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::error::{BotLogicError, BotResult};
use crate::ports::{DataApiPort, DataApiStateStorePort};

/// Maximum transitions processed in a single `tick` call (`BotDataApiStatusWorker.cs:29`).
pub const STATUS_WORKER_BATCH_LIMIT: usize = 20;

/// Parameters for a single [`BotDataApiStatusWorker::tick`] call.
#[derive(Debug, Clone, Copy)]
pub struct StatusWorkerTickParams<'a> {
    pub db_path: &'a Path,
    pub bot_id: i64,
    pub canonical_bot_id: Option<i64>,
    pub enabled: bool,
    pub now_utc: DateTime<Utc>,
}

/// Explicitly invoked, serial delivery worker for canonical bot Telegram blocked/unblocked
/// status transitions (`BotDataApiStatusWorker.cs`).
pub struct BotDataApiStatusWorker {
    dispatch_lock: Semaphore,
    next_allowed_utc: Mutex<DateTime<Utc>>,
}

impl Default for BotDataApiStatusWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl BotDataApiStatusWorker {
    /// Creates a new status worker with no active rate-limit cooldown.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dispatch_lock: Semaphore::new(1),
            next_allowed_utc: Mutex::new(DateTime::<Utc>::MIN_UTC),
        }
    }

    /// Returns the bot-wide cooldown instant set by the last HTTP 429 response.
    #[must_use]
    pub fn next_allowed_utc(&self) -> DateTime<Utc> {
        *self.next_allowed_utc.lock()
    }

    /// Claims up to 20 due Telegram blocked/unblocked transitions and reports them serially to
    /// Data API. Staging/non-canonical bots (`canonical_bot_id != Some(bot_id)`) are a no-op.
    ///
    /// Never holds any synchronous lock across `.await`.
    pub async fn tick(
        &self,
        data_api: &dyn DataApiPort,
        data_api_store: &dyn DataApiStateStorePort,
        params: &StatusWorkerTickParams<'_>,
    ) -> BotResult<usize> {
        let StatusWorkerTickParams {
            db_path,
            bot_id,
            canonical_bot_id,
            enabled,
            now_utc,
        } = *params;
        // Staging and production share personal addresses, but blocking a staging bot
        // must never report a canonical block.
        if !enabled || bot_id <= 0 || canonical_bot_id != Some(bot_id) {
            return Ok(0);
        }

        // Non-blocking serial execution guard: skip if another tick is already running.
        let Ok(_permit) = self.dispatch_lock.try_acquire() else {
            return Ok(0);
        };

        if now_utc < self.next_allowed_utc() {
            return Ok(0);
        }

        let tick_started = Instant::now();
        let mut completed = 0usize;
        for _ in 0..STATUS_WORKER_BATCH_LIMIT {
            let claim_now = now_utc
                + Duration::seconds(i64::try_from(tick_started.elapsed().as_secs()).unwrap_or(0));
            let Some(claim) = data_api_store
                .try_claim_next_status(db_path, bot_id, claim_now)
                .await?
            else {
                break;
            };

            match data_api
                .report_telegram_status(claim.telegram_user_id, claim.blocked)
                .await
            {
                Ok(_) => {
                    if data_api_store.complete_status(db_path, &claim).await? {
                        completed += 1;
                    }
                }
                Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
                Err(err) => {
                    let (classification, status_code, retry_after_secs) = match &err {
                        BotLogicError::DataApi {
                            classification,
                            status_code,
                            retry_after_secs,
                            ..
                        } => (classification.as_str(), *status_code, *retry_after_secs),
                        _ => ("delivery_failed", None, None),
                    };

                    // A Telegram user that has never registered a personal address on Data API
                    // returns 404 (not_found); there is no remote user record to block/unblock,
                    // so acknowledge the transition and continue draining the rest of the outbox.
                    if status_code == Some(404)
                        || matches!(classification, "not_found" | "user_not_found")
                    {
                        if data_api_store.complete_status(db_path, &claim).await? {
                            completed += 1;
                        }
                        continue;
                    }

                    let finished_at = now_utc
                        + Duration::seconds(
                            i64::try_from(tick_started.elapsed().as_secs()).unwrap_or(0),
                        );
                    let delay_secs =
                        compute_status_retry_delay_secs(claim.attempts, retry_after_secs);
                    let retry_at =
                        finished_at + Duration::seconds(i64::try_from(delay_secs).unwrap_or(3600));
                    data_api_store
                        .retry_status(db_path, &claim, retry_at, classification)
                        .await?;

                    if status_code == Some(429) {
                        // Bot-wide cooldown follows the server's Retry-After window rather than
                        // an individual user row's exponential attempt backoff.
                        let global_wait = retry_after_secs.unwrap_or(30).clamp(1, 3600);
                        *self.next_allowed_utc.lock() = finished_at
                            + Duration::seconds(i64::try_from(global_wait).unwrap_or(30));
                    }
                    // Avoid spinning on persistent authentication, network, or rate-limit errors.
                    break;
                }
            }
        }

        Ok(completed)
    }
}

/// Computes retry delay seconds matching `BotDataApiStatusWorker.cs:47-49`:
/// `min(3600, 30 * 2^min(attempts, 7))`, honoring larger `retry_after_secs`, minimum `1s`.
#[must_use]
pub fn compute_status_retry_delay_secs(attempts: i32, retry_after_secs: Option<u64>) -> u64 {
    let exp = u32::try_from(attempts.clamp(0, 7)).unwrap_or(7);
    let base = 30_u64.saturating_mul(1_u64 << exp).min(3600);
    let with_header = match retry_after_secs {
        Some(requested) if requested > base => requested,
        _ => base,
    };
    with_header.max(1)
}
