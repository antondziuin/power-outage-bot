use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::clock::{Clock, SystemClock};
use crate::error::{DtekSourceUnavailableError, InvalidArgumentError};

/// Default minimum spacing between request starts to the same origin (750 ms).
pub const DEFAULT_ORIGIN_PACING: Duration = Duration::from_millis(750);
/// Default initial exponential cooldown on origin suspension (5 minutes).
pub const DEFAULT_INITIAL_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// Default maximum exponential cooldown on origin suspension (30 minutes).
pub const DEFAULT_MAX_COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// Error returned by `DtekRequestCoordinator` operations.
#[derive(Debug, Error)]
pub enum CoordinatorError {
    #[error(transparent)]
    InvalidArgument(#[from] InvalidArgumentError),
    #[error(transparent)]
    SourceUnavailable(#[from] DtekSourceUnavailableError),
    #[error("Request acquisition canceled.")]
    Canceled,
}

/// Active per-origin lease; dropping releases the origin lock so the next queued caller can proceed.
#[derive(Debug)]
pub struct RequestLease {
    _permit: OwnedSemaphorePermit,
}

#[derive(Debug)]
struct SourceState {
    request_lock: Arc<Semaphore>,
    inner: Mutex<SourceInner>,
}

#[derive(Debug)]
struct SourceInner {
    last_started_at_utc: Option<DateTime<Utc>>,
    retry_at_utc: Option<DateTime<Utc>>,
    last_cooldown: Duration,
    generation: u64,
}

impl SourceState {
    fn new() -> Self {
        Self {
            request_lock: Arc::new(Semaphore::new(1)),
            inner: Mutex::new(SourceInner {
                last_started_at_utc: None,
                retry_at_utc: None,
                last_cooldown: Duration::ZERO,
                generation: 0,
            }),
        }
    }
}

/// Coordinates requests to each source origin within the current process.
///
/// Faithfully ports `Shared/DtekRequestCoordinator.cs`:
/// - Serializes requests per HTTP/HTTPS origin (scheme + host + port, default ports normalized).
/// - Enforces minimum start-to-start pacing (750 ms default) while holding the origin lease.
/// - Exponentially backs off origin cooldowns (5 -> 10 -> 20 -> 30 min) without overflow and
///   honors longer server-provided `Retry-After` pauses without ever shortening an active pause.
/// - Tracks cache invalidation generations per origin.
#[derive(Debug)]
pub struct DtekRequestCoordinator {
    clock: Arc<dyn Clock>,
    sources: DashMap<String, Arc<SourceState>>,
}

impl Default for DtekRequestCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl DtekRequestCoordinator {
    pub fn new() -> Self {
        Self::with_clock(SystemClock::shared())
    }

    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            sources: DashMap::new(),
        }
    }

    /// Acquires exclusive per-origin access after honoring any active cooldown and minimum pacing.
    pub async fn acquire(
        &self,
        source_url: &str,
        minimum_interval: Duration,
        cancel: CancellationToken,
    ) -> Result<RequestLease, CoordinatorError> {
        if cancel.is_cancelled() {
            return Err(CoordinatorError::Canceled);
        }

        let source = self.get_source(source_url)?;
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CoordinatorError::Canceled),
            res = Arc::clone(&source.request_lock).acquire_owned() => {
                match res {
                    Ok(permit) => permit,
                    Err(_) => return Err(CoordinatorError::Canceled),
                }
            }
        };

        loop {
            if cancel.is_cancelled() {
                drop(permit);
                return Err(CoordinatorError::Canceled);
            }

            let wait = {
                let mut inner = source.inner.lock();
                let now = self.clock.now_utc();
                if let Some(retry_at) = inner.retry_at_utc {
                    if now < retry_at {
                        drop(inner);
                        drop(permit);
                        return Err(CoordinatorError::SourceUnavailable(
                            DtekSourceUnavailableError::new(source_url, retry_at, None),
                        ));
                    }
                }

                let wait = match inner.last_started_at_utc {
                    Some(started) => {
                        let elapsed = (now - started).to_std().unwrap_or(Duration::ZERO);
                        minimum_interval.saturating_sub(elapsed)
                    }
                    None => Duration::ZERO,
                };

                if wait.is_zero() {
                    inner.last_started_at_utc = Some(now);
                    return Ok(RequestLease { _permit: permit });
                }
                wait
            };

            // Keep the origin lease while pacing so another caller cannot start sooner.
            // Recheck cooldown after the delay because a previous result may suspend the source.
            if self.clock.sleep(wait, cancel.clone()).await.is_err() {
                drop(permit);
                return Err(CoordinatorError::Canceled);
            }
        }
    }

    /// Returns `Err(SourceUnavailable)` if the origin is currently cooling down.
    pub fn check_cooldown(&self, source_url: &str) -> Result<(), CoordinatorError> {
        let source = self.get_source(source_url)?;
        let inner = source.inner.lock();
        let now = self.clock.now_utc();
        if let Some(retry_at) = inner.retry_at_utc {
            if now < retry_at {
                return Err(CoordinatorError::SourceUnavailable(
                    DtekSourceUnavailableError::new(source_url, retry_at, None),
                ));
            }
        }
        Ok(())
    }

    /// Suspends the origin with exponential backoff (bounded by `max_cooldown`) and increments
    /// its cache generation. Server `retry_after` may exceed `max_cooldown`, and an existing
    /// longer pause is never shortened.
    pub fn suspend(
        &self,
        source_url: &str,
        initial_cooldown: Duration,
        max_cooldown: Duration,
        retry_after: Option<Duration>,
    ) -> Result<DateTime<Utc>, CoordinatorError> {
        if initial_cooldown.is_zero() {
            return Err(CoordinatorError::InvalidArgument(
                InvalidArgumentError::new("Initial cooldown must be positive."),
            ));
        }
        if max_cooldown < initial_cooldown {
            return Err(CoordinatorError::InvalidArgument(
                InvalidArgumentError::new("Max cooldown must be at least initial cooldown."),
            ));
        }

        let source = self.get_source(source_url)?;
        let mut inner = source.inner.lock();

        let next_cooldown = if inner.last_cooldown.is_zero() {
            initial_cooldown
        } else {
            inner
                .last_cooldown
                .saturating_mul(2)
                .min(max_cooldown)
                .max(initial_cooldown)
        };
        inner.last_cooldown = next_cooldown;

        let effective = match retry_after {
            Some(server_pause) if server_pause > next_cooldown => server_pause,
            _ => next_cooldown,
        };

        let now = self.clock.now_utc();
        let mut retry_at = chrono::Duration::from_std(effective)
            .ok()
            .and_then(|delta| now.checked_add_signed(delta))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);

        if let Some(previous) = inner.retry_at_utc {
            if previous > retry_at {
                retry_at = previous;
            }
        }

        inner.retry_at_utc = Some(retry_at);
        inner.generation = inner.generation.saturating_add(1);
        Ok(retry_at)
    }

    /// Returns the current cache invalidation generation for the origin.
    pub fn get_generation(&self, source_url: &str) -> Result<u64, CoordinatorError> {
        let source = self.get_source(source_url)?;
        let generation = source.inner.lock().generation;
        Ok(generation)
    }

    /// Invalidates cached responses for this origin without delaying subsequent requests.
    pub fn invalidate_cache(&self, source_url: &str) -> Result<(), CoordinatorError> {
        let source = self.get_source(source_url)?;
        let mut inner = source.inner.lock();
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Records a successful request. Does not clear an active cooldown; clears expired cooldown
    /// and resets exponential backoff after expiry.
    pub fn record_success(&self, source_url: &str) -> Result<(), CoordinatorError> {
        let source = self.get_source(source_url)?;
        let mut inner = source.inner.lock();
        if let Some(retry_at) = inner.retry_at_utc {
            if self.clock.now_utc() < retry_at {
                return Ok(());
            }
        }
        inner.retry_at_utc = None;
        inner.last_cooldown = Duration::ZERO;
        Ok(())
    }

    /// Returns remaining cooldown duration for this origin, if currently paused.
    pub fn get_remaining_cooldown(
        &self,
        source_url: &str,
    ) -> Result<Option<Duration>, CoordinatorError> {
        let source = self.get_source(source_url)?;
        let inner = source.inner.lock();
        let now = self.clock.now_utc();
        let remaining = match inner.retry_at_utc {
            Some(retry_at) if retry_at > now => (retry_at - now).to_std().ok(),
            _ => None,
        };
        Ok(remaining)
    }

    fn get_source(&self, source_url: &str) -> Result<Arc<SourceState>, CoordinatorError> {
        let origin = normalize_origin(source_url)?;
        let entry = self
            .sources
            .entry(origin)
            .or_insert_with(|| Arc::new(SourceState::new()));
        Ok(Arc::clone(entry.value()))
    }
}

fn normalize_origin(source_url: &str) -> Result<String, CoordinatorError> {
    let parsed = Url::parse(source_url).map_err(|_| {
        CoordinatorError::InvalidArgument(InvalidArgumentError::new(
            "The source must be an absolute HTTP or HTTPS URL.",
        ))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(CoordinatorError::InvalidArgument(
            InvalidArgumentError::new("The source must be an absolute HTTP or HTTPS URL."),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(CoordinatorError::InvalidArgument(
            InvalidArgumentError::new("The source must be an absolute HTTP or HTTPS URL."),
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::test_clock::MockClock;
    use chrono::TimeZone;
    use tokio::sync::Notify;

    const SOURCE_URL: &str = "https://example.test/ua/shutdowns";

    fn start_utc() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn same_origin_is_serialized_while_different_origins_proceed() {
        let clock = MockClock::new(start_utc());
        let coordinator = Arc::new(DtekRequestCoordinator::with_clock(clock));
        let first = coordinator
            .acquire(SOURCE_URL, Duration::ZERO, CancellationToken::new())
            .await
            .unwrap();

        let coord_clone = Arc::clone(&coordinator);
        let waiting = tokio::spawn(async move {
            coord_clone
                .acquire(
                    "https://EXAMPLE.test:443/ua/ajax",
                    Duration::ZERO,
                    CancellationToken::new(),
                )
                .await
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        let _diff_host = coordinator
            .acquire(
                "https://other.test/ua/ajax",
                Duration::ZERO,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let _diff_port = coordinator
            .acquire(
                "https://example.test:8443/ua/ajax",
                Duration::ZERO,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!waiting.is_finished());

        drop(first);
        let second = waiting.await.unwrap().unwrap();
        drop(second);
    }

    #[tokio::test]
    async fn pacing_measures_time_between_starts_and_waits_for_remainder() {
        let clock = MockClock::new(start_utc());
        let coordinator = DtekRequestCoordinator::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        let first = coordinator
            .acquire(SOURCE_URL, Duration::from_secs(1), CancellationToken::new())
            .await
            .unwrap();
        clock.advance(Duration::from_millis(750));
        drop(first);

        let second = coordinator
            .acquire(SOURCE_URL, Duration::from_secs(1), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(clock.recorded_sleeps(), vec![Duration::from_millis(250)]);
        drop(second);

        let _third = coordinator
            .acquire(SOURCE_URL, Duration::from_secs(1), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            clock.recorded_sleeps(),
            vec![Duration::from_millis(250), Duration::from_secs(1)]
        );
    }

    #[tokio::test]
    async fn invalidate_cache_advances_generation_without_pausing_or_resetting_pacing() {
        let clock = MockClock::new(start_utc());
        let coordinator = DtekRequestCoordinator::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        {
            let _first = coordinator
                .acquire(SOURCE_URL, DEFAULT_ORIGIN_PACING, CancellationToken::new())
                .await
                .unwrap();
            clock.advance(Duration::from_millis(250));
            coordinator.invalidate_cache(SOURCE_URL).unwrap();
        }

        assert_eq!(
            coordinator
                .get_generation("https://example.test/ua/ajax")
                .unwrap(),
            1
        );
        assert_eq!(
            coordinator
                .get_generation("https://other.test/ua/ajax")
                .unwrap(),
            0
        );
        assert_eq!(
            coordinator.get_remaining_cooldown(SOURCE_URL).unwrap(),
            None
        );
        coordinator.check_cooldown(SOURCE_URL).unwrap();

        let _next = coordinator
            .acquire(SOURCE_URL, DEFAULT_ORIGIN_PACING, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(clock.recorded_sleeps(), vec![Duration::from_millis(500)]);
    }

    #[tokio::test]
    async fn repeated_suspends_backoff_exponentially_to_max() {
        let clock = MockClock::new(start_utc());
        let coordinator = DtekRequestCoordinator::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        for minutes in [5u64, 10, 20, 30, 30] {
            let expected = Duration::from_secs(minutes * 60);
            let retry_at = coordinator
                .suspend(
                    SOURCE_URL,
                    DEFAULT_INITIAL_COOLDOWN,
                    DEFAULT_MAX_COOLDOWN,
                    None,
                )
                .unwrap();
            assert_eq!(
                retry_at,
                clock.now_utc() + chrono::Duration::seconds((minutes * 60) as i64)
            );
            assert_eq!(
                coordinator.get_remaining_cooldown(SOURCE_URL).unwrap(),
                Some(expected)
            );
            clock.advance(expected);
            assert_eq!(
                coordinator.get_remaining_cooldown(SOURCE_URL).unwrap(),
                None
            );
        }
        assert_eq!(coordinator.get_generation(SOURCE_URL).unwrap(), 5);
    }

    #[tokio::test]
    async fn server_retry_after_exceeds_max_and_cannot_be_shortened() {
        let clock = MockClock::new(start_utc());
        let coordinator = DtekRequestCoordinator::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        let requested = Duration::from_secs(2 * 3600);
        let retry_at = coordinator
            .suspend(
                SOURCE_URL,
                DEFAULT_INITIAL_COOLDOWN,
                DEFAULT_MAX_COOLDOWN,
                Some(requested),
            )
            .unwrap();
        assert_eq!(retry_at, clock.now_utc() + chrono::Duration::hours(2));
        clock.advance(Duration::from_secs(60));

        let second = coordinator
            .suspend(
                SOURCE_URL,
                DEFAULT_INITIAL_COOLDOWN,
                DEFAULT_MAX_COOLDOWN,
                None,
            )
            .unwrap();
        assert_eq!(second, retry_at);
        assert_eq!(
            coordinator.get_remaining_cooldown(SOURCE_URL).unwrap(),
            Some(Duration::from_secs(119 * 60))
        );
        assert_eq!(coordinator.get_generation(SOURCE_URL).unwrap(), 2);
    }

    #[tokio::test]
    async fn success_during_cooldown_cannot_clear_it_but_after_expiry_resets_backoff() {
        let clock = MockClock::new(start_utc());
        let coordinator = DtekRequestCoordinator::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        coordinator
            .suspend(
                SOURCE_URL,
                DEFAULT_INITIAL_COOLDOWN,
                DEFAULT_MAX_COOLDOWN,
                None,
            )
            .unwrap();
        coordinator.record_success(SOURCE_URL).unwrap();
        assert!(matches!(
            coordinator.check_cooldown(SOURCE_URL),
            Err(CoordinatorError::SourceUnavailable(_))
        ));

        clock.advance(DEFAULT_INITIAL_COOLDOWN);
        coordinator.check_cooldown(SOURCE_URL).unwrap();
        coordinator.record_success(SOURCE_URL).unwrap();

        let retry_at = coordinator
            .suspend(
                SOURCE_URL,
                DEFAULT_INITIAL_COOLDOWN,
                DEFAULT_MAX_COOLDOWN,
                None,
            )
            .unwrap();
        assert_eq!(retry_at, clock.now_utc() + chrono::Duration::minutes(5));
    }

    #[tokio::test]
    async fn cooldown_during_pacing_rejects_and_releases_lease() {
        let pacing_started = Arc::new(Notify::new());
        let release_pacing = Arc::new(Notify::new());
        let ps = Arc::clone(&pacing_started);
        let rp = Arc::clone(&release_pacing);

        let clock = MockClock::with_delay_hook(
            start_utc(),
            Arc::new(move |_dur, cancel| {
                let ps = Arc::clone(&ps);
                let rp = Arc::clone(&rp);
                Box::pin(async move {
                    ps.notify_one();
                    tokio::select! {
                        _ = cancel.cancelled() => Err(crate::clock::SleepCanceled),
                        _ = rp.notified() => Ok(()),
                    }
                })
            }),
        );
        let coordinator = Arc::new(DtekRequestCoordinator::with_clock(
            Arc::clone(&clock) as Arc<dyn Clock>
        ));

        let first = coordinator
            .acquire(SOURCE_URL, Duration::ZERO, CancellationToken::new())
            .await
            .unwrap();
        drop(first);

        let coord_clone = Arc::clone(&coordinator);
        let waiting = tokio::spawn(async move {
            coord_clone
                .acquire(SOURCE_URL, Duration::from_secs(1), CancellationToken::new())
                .await
        });
        pacing_started.notified().await;
        coordinator
            .suspend(
                SOURCE_URL,
                DEFAULT_INITIAL_COOLDOWN,
                DEFAULT_MAX_COOLDOWN,
                None,
            )
            .unwrap();
        clock.advance(Duration::from_secs(1));
        release_pacing.notify_one();

        let err = waiting.await.unwrap().unwrap_err();
        assert!(matches!(err, CoordinatorError::SourceUnavailable(_)));

        clock.advance(DEFAULT_INITIAL_COOLDOWN);
        let _next = coordinator
            .acquire(SOURCE_URL, Duration::ZERO, CancellationToken::new())
            .await
            .unwrap();
    }
}
