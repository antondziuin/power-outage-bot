use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

/// Abstract clock and cancellable sleep provider for deterministic time-based tests.
pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now_utc(&self) -> DateTime<Utc>;
    fn monotonic_elapsed_since_origin(&self) -> Duration;

    fn sleep(
        &self,
        duration: Duration,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<(), SleepCanceled>> + Send + '_>>;
}

/// Returned when a clock sleep is interrupted by caller cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepCanceled;

/// Production system clock backed by `Utc::now`, monotonic `Instant`, and `tokio::time::sleep`.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn shared() -> Arc<dyn Clock> {
        Arc::new(Self::new())
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn monotonic_elapsed_since_origin(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep(
        &self,
        duration: Duration,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<(), SleepCanceled>> + Send + '_>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(SleepCanceled);
            }
            if duration.is_zero() {
                return Ok(());
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SleepCanceled),
                _ = tokio::time::sleep(duration) => Ok(()),
            }
        })
    }
}

#[cfg(test)]
pub mod test_clock {
    use super::*;
    use parking_lot::Mutex;

    type DelayHook = Arc<
        dyn Fn(
                Duration,
                CancellationToken,
            ) -> Pin<Box<dyn Future<Output = Result<(), SleepCanceled>> + Send>>
            + Send
            + Sync,
    >;

    pub struct MockClock {
        state: Mutex<MockClockState>,
        delay_hook: Option<DelayHook>,
    }

    struct MockClockState {
        utc: DateTime<Utc>,
        mono: Duration,
        sleeps: Vec<Duration>,
    }

    impl std::fmt::Debug for MockClock {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let state = self.state.lock();
            f.debug_struct("MockClock")
                .field("utc", &state.utc)
                .field("mono", &state.mono)
                .field("sleeps", &state.sleeps)
                .finish()
        }
    }

    impl MockClock {
        pub fn new(start_utc: DateTime<Utc>) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockClockState {
                    utc: start_utc,
                    mono: Duration::ZERO,
                    sleeps: Vec::new(),
                }),
                delay_hook: None,
            })
        }

        pub fn with_delay_hook(start_utc: DateTime<Utc>, hook: DelayHook) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockClockState {
                    utc: start_utc,
                    mono: Duration::ZERO,
                    sleeps: Vec::new(),
                }),
                delay_hook: Some(hook),
            })
        }

        pub fn advance(&self, delta: Duration) {
            let mut state = self.state.lock();
            if let Ok(chrono_delta) = chrono::Duration::from_std(delta) {
                state.utc += chrono_delta;
            }
            state.mono = state.mono.saturating_add(delta);
        }

        pub fn recorded_sleeps(&self) -> Vec<Duration> {
            self.state.lock().sleeps.clone()
        }
    }

    impl Clock for MockClock {
        fn now_utc(&self) -> DateTime<Utc> {
            self.state.lock().utc
        }

        fn monotonic_elapsed_since_origin(&self) -> Duration {
            self.state.lock().mono
        }

        fn sleep(
            &self,
            duration: Duration,
            cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<(), SleepCanceled>> + Send + '_>> {
            if let Some(hook) = &self.delay_hook {
                let fut = hook(duration, cancel);
                return Box::pin(fut);
            }
            Box::pin(async move {
                if cancel.is_cancelled() {
                    return Err(SleepCanceled);
                }
                {
                    let mut state = self.state.lock();
                    state.sleeps.push(duration);
                    if let Ok(chrono_delta) = chrono::Duration::from_std(duration) {
                        state.utc += chrono_delta;
                    }
                    state.mono = state.mono.saturating_add(duration);
                }
                Ok(())
            })
        }
    }
}
