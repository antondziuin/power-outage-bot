//! Central DTEK Data API `/telegram/changes` long-poll consumer and durable job dispatcher.
//!
//! Ported from `TelegramChannelOutageBotHostedService.ChangeFeed.cs`.
//! Computes the exact endpoint/credential scope hash (`change_feed_scope`), tracks cursor
//! progression and history-reset rewinds safely, dispatches `region`, `address`, and
//! `address-graph` jobs via async callback closures with exponential backoff
//! (`min(30, 2^(attempt-1))`), and releases leases cleanly on cancellation.

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::error::{BotLogicError, BotResult};
use crate::fingerprints::change_feed_scope;
use crate::ports::{DataApiChangeCursor, DataApiChangePage, DataApiPort, DataApiStateStorePort};
use crate::state::StateHandle;

/// Default number of concurrent regional change-hint workers (`ChangeFeed.cs:42`).
pub const DEFAULT_REGIONAL_CHANGE_WORKERS: usize = 3;

/// Boxed future returned by a change-hint callback (`Ok(true)` = done, `Ok(false)` = defer/retry).
pub type ChangeHintFuture = Pin<Box<dyn Future<Output = BotResult<bool>> + Send>>;

/// Boxed future returned by the rewind state-reset callback.
pub type ResetStateFuture = Pin<Box<dyn Future<Output = BotResult<()>> + Send>>;

/// Async callback closures invoked by [`ChangeFeedRunner`] for each dispatched hint kind
/// and on API history rewind.
#[derive(Clone)]
pub struct ChangeFeedHandlers {
    pub on_region: Arc<dyn Fn(String, i64) -> ChangeHintFuture + Send + Sync>,
    pub on_address: Arc<dyn Fn(String, i64) -> ChangeHintFuture + Send + Sync>,
    pub on_address_graph: Arc<dyn Fn(String, i64) -> ChangeHintFuture + Send + Sync>,
    pub on_reset: Arc<dyn Fn() -> ResetStateFuture + Send + Sync>,
}

impl ChangeFeedHandlers {
    /// Constructs [`ChangeFeedHandlers`] from ergonomic async closures.
    pub fn new<FR, FutR, FA, FutA, FG, FutG, FReset, FutReset>(
        on_region: FR,
        on_address: FA,
        on_address_graph: FG,
        on_reset: FReset,
    ) -> Self
    where
        FR: Fn(String, i64) -> FutR + Send + Sync + 'static,
        FutR: Future<Output = BotResult<bool>> + Send + 'static,
        FA: Fn(String, i64) -> FutA + Send + Sync + 'static,
        FutA: Future<Output = BotResult<bool>> + Send + 'static,
        FG: Fn(String, i64) -> FutG + Send + Sync + 'static,
        FutG: Future<Output = BotResult<bool>> + Send + 'static,
        FReset: Fn() -> FutReset + Send + Sync + 'static,
        FutReset: Future<Output = BotResult<()>> + Send + 'static,
    {
        Self {
            on_region: Arc::new(move |t, v| Box::pin(on_region(t, v))),
            on_address: Arc::new(move |t, v| Box::pin(on_address(t, v))),
            on_address_graph: Arc::new(move |t, v| Box::pin(on_address_graph(t, v))),
            on_reset: Arc::new(move || Box::pin(on_reset())),
        }
    }
}

/// Result of one [`ChangeFeedRunner::poll_once`] long-poll step.
#[derive(Debug, Clone)]
pub enum ChangeFeedPollOutcome {
    /// Cursor unchanged and `reset == false`; idle briefly before polling again.
    Idle,
    /// Page saved durably with queued hints and updated cursor.
    Queued {
        cursor: DataApiChangeCursor,
        regions_queued: usize,
        addresses_queued: usize,
        initialized: bool,
    },
    /// Store rejected cursor CAS due to concurrent update; caller should reload cursor.
    CursorConflict,
    /// API returned `reset == true` with epoch change or cursor rewind; dispatchers must stop,
    /// clear publication change-feed state, and then save this page.
    RewindRequired {
        previous: DataApiChangeCursor,
        page: DataApiChangePage,
    },
    /// Poll returned an API or transport error; caller should back off for `delay`.
    Backoff {
        classification: String,
        status_code: Option<u16>,
        delay: Duration,
    },
}

/// Result of one [`ChangeFeedRunner::dispatch_one`] job-dispatch step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeFeedDispatchOutcome {
    /// No job currently due for `kind`; wait up to `next_delay` or until signalled.
    Idle { next_delay: Duration },
    /// Job completed and acknowledged (`retry_at_utc = None`).
    Completed {
        kind: String,
        target: String,
        version: i64,
        wake_address_graph: bool,
    },
    /// Job returned `Ok(false)` or error; rescheduled with exponential backoff.
    Deferred {
        kind: String,
        target: String,
        version: i64,
        retry_in: Duration,
    },
    /// Cancellation fired during dispatch; lease was released cleanly back to the queue.
    CancelledLeaseReleased {
        kind: String,
        target: String,
        version: i64,
    },
}

/// Change-feed long-poll consumer and multi-lane job dispatcher (`ChangeFeed.cs`).
#[derive(Clone)]
pub struct ChangeFeedRunner {
    pub db_path: PathBuf,
    pub bot_id: i64,
    pub scope: String,
    pub regional_workers: usize,
}

impl fmt::Debug for ChangeFeedRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChangeFeedRunner")
            .field("db_path", &self.db_path)
            .field("bot_id", &self.bot_id)
            .field("scope", &self.scope)
            .field("regional_workers", &self.regional_workers)
            .finish()
    }
}

impl ChangeFeedRunner {
    /// Creates a new runner scoped to `(bot_id, base_url, service_token)` using the exact
    /// SHA-256 uppercase `change_feed_scope` hash (`ChangeFeed.cs:36`).
    #[must_use]
    pub fn new(db_path: PathBuf, bot_id: i64, base_url: &str, service_token: &str) -> Self {
        let connection_key = format!("{base_url}\n{service_token}");
        let scope = change_feed_scope(bot_id, &connection_key);
        Self {
            db_path,
            bot_id,
            scope,
            regional_workers: DEFAULT_REGIONAL_CHANGE_WORKERS,
        }
    }

    /// Executes a single `/telegram/changes` poll step, classifying idle, queued, cursor conflict,
    /// rewind-required, or retryable error backoff (`ChangeFeed.cs:70-118`).
    pub async fn poll_once(
        &self,
        data_api: &dyn DataApiPort,
        data_api_store: &dyn DataApiStateStorePort,
        cursor: Option<&DataApiChangeCursor>,
        consecutive_failures: &mut u32,
    ) -> BotResult<ChangeFeedPollOutcome> {
        let page = match data_api.get_telegram_changes(cursor).await {
            Ok(page) => page,
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(err) => {
                *consecutive_failures = (*consecutive_failures + 1).min(8);
                let (classification, status_code, retry_after) = match &err {
                    BotLogicError::DataApi {
                        classification,
                        status_code,
                        retry_after_secs,
                        ..
                    } => (classification.clone(), *status_code, *retry_after_secs),
                    e if critical_error(e) => ("critical".to_string(), None, None),
                    _ => ("transport_error".to_string(), None, None),
                };
                let delay =
                    compute_receive_backoff(*consecutive_failures, status_code, retry_after);
                if *consecutive_failures == 1 {
                    warn!(
                        classification = %classification,
                        status_code = ?status_code,
                        "DTEK change feed unavailable; scheduled synchronization continues."
                    );
                }
                return Ok(ChangeFeedPollOutcome::Backoff {
                    classification,
                    status_code,
                    delay,
                });
            }
        };

        *consecutive_failures = 0;

        let cursor_changed = cursor.is_none_or(|prev| prev != &page.cursor);
        if !cursor_changed && !page.reset {
            return Ok(ChangeFeedPollOutcome::Idle);
        }

        if let Some(prev) = cursor {
            if page.reset || is_cursor_rewind(prev, &page) {
                return Ok(ChangeFeedPollOutcome::RewindRequired {
                    previous: prev.clone(),
                    page,
                });
            }
        }

        let saved = data_api_store
            .save_change_page(&self.db_path, &self.scope, cursor, &page)
            .await?;
        if !saved {
            return Ok(ChangeFeedPollOutcome::CursorConflict);
        }

        let initialized = cursor.is_none() || page.reset;
        if initialized {
            info!(
                regional = page.cursor.regional,
                address = page.cursor.address,
                reset = page.reset,
                "DTEK change feed checkpoint initialized."
            );
        }

        Ok(ChangeFeedPollOutcome::Queued {
            cursor: page.cursor,
            regions_queued: page.regions.len(),
            addresses_queued: page.addresses.len(),
            initialized,
        })
    }

    /// Claims and dispatches at most one queued job of `kind` (`"region"`, `"address"`, or
    /// `"address-graph"`), with exponential retry backoff and clean lease release on cancellation
    /// (`ChangeFeed.cs:122-163`).
    pub async fn dispatch_one(
        &self,
        kind: &str,
        data_api_store: &dyn DataApiStateStorePort,
        handlers: &ChangeFeedHandlers,
        cancel: &CancellationToken,
        now_utc: DateTime<Utc>,
    ) -> BotResult<ChangeFeedDispatchOutcome> {
        if cancel.is_cancelled() {
            return Err(BotLogicError::Cancelled);
        }

        let Some(job) = data_api_store
            .claim_change(&self.db_path, &self.scope, kind, now_utc)
            .await?
        else {
            let next_delay = data_api_store
                .next_change_delay(&self.db_path, &self.scope, kind, now_utc)
                .await?;
            return Ok(ChangeFeedDispatchOutcome::Idle { next_delay });
        };

        let dispatch_started = std::time::Instant::now();
        let fut = match kind {
            "region" => (handlers.on_region)(job.target.clone(), job.version),
            "address" => (handlers.on_address)(job.target.clone(), job.version),
            _ => (handlers.on_address_graph)(job.target.clone(), job.version),
        };

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                // Release lease cleanly on normal shutdown within a bounded 2s timeout.
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    data_api_store.finish_change(&self.db_path, &self.scope, kind, &job, Some(now_utc)),
                )
                .await;
                return Ok(ChangeFeedDispatchOutcome::CancelledLeaseReleased {
                    kind: kind.to_string(),
                    target: job.target,
                    version: job.version,
                });
            }
            res = fut => res,
        };

        let mut rate_limit_retry_secs: Option<u64> = None;
        let done = match outcome {
            Ok(completed) => completed,
            Err(BotLogicError::Cancelled) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    data_api_store.finish_change(
                        &self.db_path,
                        &self.scope,
                        kind,
                        &job,
                        Some(now_utc),
                    ),
                )
                .await;
                return Ok(ChangeFeedDispatchOutcome::CancelledLeaseReleased {
                    kind: kind.to_string(),
                    target: job.target,
                    version: job.version,
                });
            }
            Err(err) => {
                if let BotLogicError::DataApi {
                    classification,
                    status_code,
                    retry_after_secs,
                    ..
                } = &err
                {
                    if *status_code == Some(429) || classification == "rate_limited" {
                        rate_limit_retry_secs = Some(retry_after_secs.unwrap_or(60).max(30));
                    }
                }
                if critical_error(&err)
                    && data_api_store
                        .record_change_fault(&self.db_path, &self.scope, Some(&job), true)
                        .await
                        .is_err()
                {
                    warn!("Could not persist critical queue fault");
                }
                if job.attempt <= 1 {
                    warn!(
                        kind = %kind,
                        version = job.version,
                        attempt = job.attempt,
                        error_type = err.kind_name(),
                        "DTEK change deferred."
                    );
                }
                false
            }
        };

        // One warning per continuously failing version, including Ok(false).
        // Never log address IDs, owners, or the raw upstream response.
        if done && job.attempt > 11 {
            info!(kind = %kind, attempt = job.attempt, "Deferred change processed");
        } else if !done && job.attempt == 11 {
            warn!(kind = %kind, attempt = job.attempt, "Change pending after ten retries");
        }
        if done {
            data_api_store
                .finish_change(&self.db_path, &self.scope, kind, &job, None)
                .await?;
            Ok(ChangeFeedDispatchOutcome::Completed {
                kind: kind.to_string(),
                target: job.target,
                version: job.version,
                wake_address_graph: kind == "address",
            })
        } else {
            let base_retry = compute_dispatch_retry_delay(job.attempt);
            let retry_in = match rate_limit_retry_secs {
                Some(secs) => base_retry.max(Duration::from_secs(secs)),
                None => base_retry,
            };
            let finished_at = now_utc
                + chrono::Duration::seconds(
                    i64::try_from(dispatch_started.elapsed().as_secs()).unwrap_or(0),
                );
            let retry_at = finished_at
                + chrono::Duration::seconds(i64::try_from(retry_in.as_secs()).unwrap_or(30));
            data_api_store
                .finish_change(&self.db_path, &self.scope, kind, &job, Some(retry_at))
                .await?;
            Ok(ChangeFeedDispatchOutcome::Deferred {
                kind: kind.to_string(),
                target: job.target,
                version: job.version,
                retry_in,
            })
        }
    }

    /// Runs a full concurrent change-feed session: one long-poll receiver plus `regional_workers`
    /// regional dispatchers, one `address` dispatcher, and one `address-graph` dispatcher.
    /// Stops all dispatchers cleanly before applying an API history rewind (`ChangeFeed.cs:30-164`).
    pub async fn run_change_feed_session(
        &self,
        data_api: Arc<dyn DataApiPort>,
        data_api_store: Arc<dyn DataApiStateStorePort>,
        handlers: Arc<ChangeFeedHandlers>,
        _state_handle: &StateHandle,
        stopping: CancellationToken,
    ) -> BotResult<()> {
        data_api_store.initialize_change_feed(&self.db_path).await?;

        let session = stopping.child_token();
        let regional_workers = self.regional_workers.max(1);
        let region_ready = Arc::new(Semaphore::new(0));
        let address_ready = Arc::new(Semaphore::new(0));
        let graph_ready = Arc::new(Semaphore::new(0));
        let rewind_slot: Arc<Mutex<Option<(DataApiChangeCursor, DataApiChangePage)>>> =
            Arc::new(Mutex::new(None));

        let mut tasks: JoinSet<BotResult<()>> = JoinSet::new();

        // Receiver task
        {
            let runner = self.clone();
            let api = Arc::clone(&data_api);
            let store = Arc::clone(&data_api_store);
            let token = session.clone();
            let region_sem = Arc::clone(&region_ready);
            let addr_sem = Arc::clone(&address_ready);
            let rewind_out = Arc::clone(&rewind_slot);
            tasks.spawn(async move {
                let mut cursor = store.get_change_cursor(&runner.db_path, &runner.scope).await?;
                let mut failures = 0u32;
                let mut recorded_fault = None;
                while !token.is_cancelled() {
                    let poll_res = tokio::select! {
                        biased;
                        () = token.cancelled() => break,
                        res = runner.poll_once(api.as_ref(), store.as_ref(), cursor.as_ref(), &mut failures) => res,
                    };
                    // Reconcile a persisted fault on the first successful poll after restart.
                    let fault = match &poll_res {
                        Ok(ChangeFeedPollOutcome::Backoff {status_code, classification,..}) =>
                            (matches!(status_code,Some(401|403)) || matches!(classification.as_str(),"auth_failed"|"critical")).then_some(true),
                        Ok(_) => Some(false),
                        Err(e) => critical_error(e).then_some(true),
                    };
                    if let Some(active)=fault.filter(|_| fault != recorded_fault) {
                        if store.record_change_fault(&runner.db_path,&runner.scope,None,active).await.is_ok(){
                            recorded_fault=Some(active);
                        } else { warn!("Could not persist feed health"); }
                    }
                    match poll_res {
                        Ok(ChangeFeedPollOutcome::Idle) => {
                            tokio::select! {
                                () = token.cancelled() => break,
                                () = tokio::time::sleep(Duration::from_millis(100)) => {}
                            }
                        }
                        Ok(ChangeFeedPollOutcome::CursorConflict) => {
                            cursor = store.get_change_cursor(&runner.db_path, &runner.scope).await?;
                        }
                        Ok(ChangeFeedPollOutcome::Queued {
                            cursor: next_cursor,
                            regions_queued,
                            addresses_queued,
                            ..
                        }) => {
                            let wake_regions = regions_queued
                                .min(regional_workers.saturating_sub(region_sem.available_permits()));
                            if wake_regions > 0 {
                                region_sem.add_permits(wake_regions);
                            }
                            if addresses_queued > 0 && addr_sem.available_permits() == 0 {
                                addr_sem.add_permits(1);
                            }
                            cursor = Some(next_cursor);
                        }
                        Ok(ChangeFeedPollOutcome::RewindRequired { previous, page }) => {
                            *rewind_out.lock() = Some((previous, page));
                            break;
                        }
                        Ok(ChangeFeedPollOutcome::Backoff { delay, .. }) => {
                            tokio::select! {
                                () = token.cancelled() => break,
                                () = tokio::time::sleep(delay) => {}
                            }
                        }
                        Err(BotLogicError::Cancelled) => break,
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            });
        }

        // Dispatcher helper closure
        let spawn_dispatcher = |tasks: &mut JoinSet<BotResult<()>>,
                                kind: &'static str,
                                ready: Arc<Semaphore>,
                                wake_graph: Option<Arc<Semaphore>>| {
            let runner = self.clone();
            let store = Arc::clone(&data_api_store);
            let cb = Arc::clone(&handlers);
            let token = session.clone();
            tasks.spawn(async move {
                while !token.is_cancelled() {
                    match runner
                        .dispatch_one(kind, store.as_ref(), &cb, &token, Utc::now())
                        .await
                    {
                        Ok(ChangeFeedDispatchOutcome::Idle { next_delay }) => {
                            let wait_dur = next_delay.max(Duration::from_millis(10));
                            tokio::select! {
                                biased;
                                () = token.cancelled() => break,
                                acquired = ready.acquire() => {
                                    if let Ok(permit) = acquired {
                                        permit.forget();
                                    } else {
                                        break;
                                    }
                                }
                                () = tokio::time::sleep(wait_dur) => {}
                            }
                        }
                        Ok(ChangeFeedDispatchOutcome::Completed {
                            wake_address_graph: true,
                            ..
                        }) => {
                            if let Some(ref g) = wake_graph {
                                if g.available_permits() == 0 {
                                    g.add_permits(1);
                                }
                            }
                        }
                        Ok(ChangeFeedDispatchOutcome::Completed { .. })
                        | Ok(ChangeFeedDispatchOutcome::Deferred { .. }) => {}
                        Ok(ChangeFeedDispatchOutcome::CancelledLeaseReleased { .. })
                        | Err(BotLogicError::Cancelled) => break,
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            });
        };

        spawn_dispatcher(
            &mut tasks,
            "address",
            Arc::clone(&address_ready),
            Some(Arc::clone(&graph_ready)),
        );
        spawn_dispatcher(&mut tasks, "address-graph", Arc::clone(&graph_ready), None);
        for _ in 0..regional_workers {
            spawn_dispatcher(&mut tasks, "region", Arc::clone(&region_ready), None);
        }

        // Wait until any worker finishes or session stops, then cancel and join all workers.
        let mut first_err: Option<BotLogicError> = None;
        if let Some(first_joined) = tasks.join_next().await {
            match first_joined {
                Ok(Err(err)) if !err.is_cancelled() => first_err = Some(err),
                Err(join_err) if !join_err.is_cancelled() => {
                    first_err = Some(BotLogicError::DataApi {
                        classification: "worker_failed".to_string(),
                        status_code: None,
                        retry_after_secs: None,
                        message: "Change feed worker task failed.".to_string(),
                    });
                }
                _ => {}
            }
        }
        session.cancel();
        while let Some(joined) = tasks.join_next().await {
            if first_err.is_none() {
                match joined {
                    Ok(Err(err)) if !err.is_cancelled() => first_err = Some(err),
                    Err(join_err) if !join_err.is_cancelled() => {
                        first_err = Some(BotLogicError::DataApi {
                            classification: "worker_failed".to_string(),
                            status_code: None,
                            retry_after_secs: None,
                            message: "Change feed worker task failed.".to_string(),
                        });
                    }
                    _ => {}
                }
            }
        }

        // Apply history rewind only AFTER every dispatcher has exited.
        let rewind = rewind_slot.lock().take();
        if let Some((previous, page)) = rewind {
            if !stopping.is_cancelled() {
                (handlers.on_reset)().await?;
                let saved = data_api_store
                    .save_change_page(&self.db_path, &self.scope, Some(&previous), &page)
                    .await?;
                if saved {
                    info!(
                        regional = page.cursor.regional,
                        address = page.cursor.address,
                        "DTEK change feed rebased after API history reset."
                    );
                } else {
                    warn!(
                        regional = page.cursor.regional,
                        address = page.cursor.address,
                        "DTEK change feed rewind skipped due to concurrent cursor update."
                    );
                }
            }
        }

        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }
}

/// Returns `true` when `page` represents an API history reset with epoch change or cursor rewind
/// (`ChangeFeed.cs:76-77`).
#[must_use]
pub fn is_cursor_rewind(previous: &DataApiChangeCursor, page: &DataApiChangePage) -> bool {
    page.reset
        && (page.cursor.epoch != previous.epoch
            || page.cursor.regional < previous.regional
            || page.cursor.address < previous.address)
}

/// Computes change-feed receiver error backoff (`ChangeFeed.cs:110-113`):
/// `60s` for `401`/`403`/`404`, `min(30, 2^min(failures, 8))` otherwise, honoring `retry_after_secs`.
#[must_use]
pub fn compute_receive_backoff(
    failures: u32,
    status_code: Option<u16>,
    retry_after_secs: Option<u64>,
) -> Duration {
    let clamped = failures.clamp(1, 8);
    let base_secs = if matches!(status_code, Some(401 | 403 | 404)) {
        60
    } else {
        (1_u64 << clamped).min(30)
    };
    let effective = retry_after_secs.map_or(base_secs, |r| r.max(base_secs));
    Duration::from_secs(effective)
}

/// Computes change-feed job dispatch retry delay (`ChangeFeed.cs:158`):
/// `min(30, 2^clamp(attempt - 1, 0, 5))` seconds.
#[must_use]
pub fn compute_dispatch_retry_delay(attempt: i32) -> Duration {
    let shift = u32::try_from((attempt.saturating_sub(1)).clamp(0, 5)).unwrap_or(0);
    Duration::from_secs((1_u64 << shift).min(30))
}

fn critical_error(err: &BotLogicError) -> bool {
    match err {
        BotLogicError::DataApi {
            status_code,
            classification,
            ..
        } => matches!(status_code, Some(401 | 403)) || classification == "auth_failed",
        BotLogicError::Configuration(_)
        | BotLogicError::Storage(_)
        | BotLogicError::ActorClosed(_) => true,
        _ => false,
    }
}
