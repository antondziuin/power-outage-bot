//! Telegram long-polling backoff, update failure skip window, periodic state-check
//! scheduling, and cooperative `tokio::task::LocalSet` update batch interleaving.
//!
//! Ported from `TelegramPollingResult.cs`, `.Polling.cs`, `.UpdateBatches.cs`, `.UpdateKinds.cs`,
//! and `UpdateInterleaver.cs`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

/// Maximum cooperative update concurrency per `getUpdates` batch.
pub const MAXIMUM_UPDATE_CONCURRENCY: usize = 64;

/// Number of retries before a persistently failing update is skipped (when also past window).
pub const MAXIMUM_UPDATE_ATTEMPTS: u32 = 3;

/// Minimum elapsed time over which an update must keep failing before skipping.
pub const MINIMUM_UPDATE_FAILURE_WINDOW: Duration = Duration::from_secs(120);

/// State comparison interval after updates have been processed.
pub const STATE_CHECK_AFTER_UPDATES_INTERVAL: Duration = Duration::from_secs(2);

/// State comparison interval while idle.
pub const STATE_CHECK_IDLE_INTERVAL: Duration = Duration::from_secs(30);

/// Shortened long-poll timeout (seconds) when a state comparison is still owed.
pub const STATE_CHECK_PENDING_POLL_SECONDS: u32 = 2;

/// Update kinds safe to interleave concurrently across distinct non-admin users.
pub const DEFAULT_CONCURRENT_UPDATE_KINDS: &[&str] = &[
    "message:/start",
    "message:/menu",
    "message:/help",
    "message:/status",
    "message:/settings",
    "message:/manage",
    "message:/channels",
    "message:/setup",
    "message:/cancel",
    "message:setup",
    "message:text",
    "callback:setup",
    "callback:shared",
    "callback:manage",
];

/// Exponential backoff for Telegram `getUpdates` failures (1s, 2s, 4s, ..., 60s, honoring `Retry-After`).
#[derive(Debug, Default, Clone)]
pub struct TelegramPollingBackoff {
    consecutive_failures: u32,
}

impl TelegramPollingBackoff {
    /// Creates a fresh backoff counter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes the next retry delay given whether the poll succeeded and any `Retry-After` hint.
    pub fn next_delay(&mut self, success: bool, retry_after: Option<Duration>) -> Duration {
        if success {
            self.consecutive_failures = 0;
            return Duration::ZERO;
        }
        self.consecutive_failures = (self.consecutive_failures + 1).min(7);
        let shift = self.consecutive_failures.saturating_sub(1);
        let base_secs = (1_u64 << shift).min(60);
        let base = Duration::from_secs(base_secs);
        match retry_after {
            Some(hint) if hint > base => hint,
            _ => base,
        }
    }

    /// Resets failure count (e.g. when `BotToken` changes).
    pub fn reset(&mut self) {
        self.consecutive_failures = 0;
    }
}

/// Tracks repeated failures per `update_id` so transient outages retry while
/// deterministic failures eventually skip instead of blocking all users forever,
/// even when multiple failing updates appear in the same batch.
#[derive(Debug, Clone, Default)]
pub struct UpdateFailureTracker {
    entries: HashMap<i64, (u32, Instant)>,
}

impl UpdateFailureTracker {
    /// Records a failure for `update_id` at `now` and returns `true` if it should be skipped.
    pub fn record_failure(&mut self, update_id: i64, now: Instant) -> bool {
        let entry = self.entries.entry(update_id).or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
        let elapsed = now.saturating_duration_since(entry.1);
        entry.0 >= MAXIMUM_UPDATE_ATTEMPTS && elapsed >= MINIMUM_UPDATE_FAILURE_WINDOW
    }

    /// Returns the highest recorded failure attempt count among currently failing updates.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.entries
            .values()
            .map(|(attempts, _)| *attempts)
            .max()
            .unwrap_or(0)
    }

    /// Clears failure tracking for `update_id` (on success or skip).
    ///
    /// Preserves attempt counters for other concurrently failing updates.
    pub fn reset_if_matching(&mut self, update_id: i64) {
        self.entries.remove(&update_id);
    }

    /// Drops failure entries for updates already at or below `last_update_id`.
    pub fn prune_up_to(&mut self, last_update_id: i64) {
        self.entries.retain(|&id, _| id > last_update_id);
    }

    /// Resets failure tracking (e.g. after switching bot tokens).
    pub fn reset(&mut self) {
        self.entries.clear();
    }
}

/// Tracks whether a state-diff save or polling-cursor save is owed.
#[derive(Debug, Default, Clone)]
pub struct StateCheckSchedule {
    pub cursor_dirty: bool,
    pub updates_since_state_save: bool,
    last_state_save: Option<Instant>,
}

impl StateCheckSchedule {
    /// Marks that an update was processed and the polling cursor moved.
    pub fn mark_update_processed(&mut self) {
        self.cursor_dirty = true;
        self.updates_since_state_save = true;
    }

    /// Records that a full state save just succeeded.
    pub fn mark_state_saved(&mut self, now: Instant) {
        self.cursor_dirty = false;
        self.updates_since_state_save = false;
        self.last_state_save = Some(now);
    }

    /// Records that a full state save succeeded, preserving `cursor_dirty` and
    /// `updates_since_state_save` when new updates arrived while the save was in flight.
    pub fn mark_state_saved_preserving_concurrent_cursor(
        &mut self,
        now: Instant,
        cursor_unchanged: bool,
    ) {
        if cursor_unchanged {
            self.cursor_dirty = false;
            self.updates_since_state_save = false;
        }
        self.last_state_save = Some(now);
    }

    /// Returns `true` when the periodic state-comparison save is due.
    pub fn is_state_check_due(&mut self, now: Instant) -> bool {
        let Some(last) = self.last_state_save else {
            self.last_state_save = Some(now);
            return self.updates_since_state_save;
        };
        let threshold = if self.updates_since_state_save {
            STATE_CHECK_AFTER_UPDATES_INTERVAL
        } else {
            STATE_CHECK_IDLE_INTERVAL
        };
        now.saturating_duration_since(last) >= threshold
    }
}

/// Classification of an incoming Telegram update for concurrency safety and telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRoute {
    /// Stable kind name (e.g. `"message:/start"`, `"callback:setup"`, `"channel"`).
    pub kind: String,
    /// Owner user ID when the update is strictly a single user's private chat interaction.
    pub user_key: Option<i64>,
}

/// Checks whether a classified update may run interleaved with other users' updates.
#[must_use]
pub fn may_route_run_concurrently(
    route: &UpdateRoute,
    is_admin: bool,
    quarantined_kinds: &HashSet<String>,
    allowed_kinds: Option<&[String]>,
) -> Option<i64> {
    let owner = route.user_key?;
    if is_admin {
        return None;
    }
    if quarantined_kinds
        .iter()
        .any(|k| k.eq_ignore_ascii_case(&route.kind))
    {
        return None;
    }
    let allowed = match allowed_kinds {
        Some(custom) => custom.iter().any(|k| k.eq_ignore_ascii_case(&route.kind)),
        None => DEFAULT_CONCURRENT_UPDATE_KINDS
            .iter()
            .any(|k| k.eq_ignore_ascii_case(&route.kind)),
    };
    allowed.then_some(owner)
}

/// Statistics for one cooperatively interleaved multi-user batch run.
#[derive(Debug, Clone, Copy, Default)]
pub struct InterleaveStats {
    pub user_lanes: usize,
    pub total_items: usize,
    pub elapsed: Duration,
}

/// Outcome of a single cooperatively interleaved user lane.
#[derive(Debug)]
pub struct LaneOutcome<E> {
    pub completed_ids: Vec<i64>,
    pub deferred_ids: Vec<i64>,
    pub failed: Option<(i64, E)>,
}

/// Runs distinct users' sequential update lanes cooperatively on the current `tokio::task::LocalSet`.
///
/// Only one lane executes synchronous Rust code at a time; lanes yield to each other at `.await`
/// points up to `concurrency` in-flight lanes, preserving per-user FIFO order without locks across `.await`.
///
/// MUST be invoked inside a `tokio::task::LocalSet` context.
pub async fn run_user_lanes_locally<T, E, F, Fut>(
    user_lanes: Vec<Vec<(i64, T)>>,
    concurrency: usize,
    handler: F,
) -> (Vec<LaneOutcome<E>>, InterleaveStats)
where
    T: 'static,
    E: 'static,
    F: Fn(i64, T) -> Fut + 'static,
    Fut: Future<Output = Result<bool, E>> + 'static,
{
    let started = Instant::now();
    let lane_count = user_lanes.len();
    let total_items: usize = user_lanes.iter().map(Vec::len).sum();
    let bounded = concurrency.clamp(1, MAXIMUM_UPDATE_CONCURRENCY);
    let semaphore = Rc::new(Semaphore::new(bounded));
    let handler = Rc::new(handler);

    let mut handles = Vec::with_capacity(lane_count);
    for lane in user_lanes {
        let sem = Rc::clone(&semaphore);
        let run_one = Rc::clone(&handler);
        handles.push(tokio::task::spawn_local(async move {
            let mut completed_ids = Vec::new();
            let mut deferred_ids = Vec::new();
            let mut failed = None;

            let _permit = match sem.acquire().await {
                Ok(p) => p,
                Err(_) => {
                    for (id, _) in lane {
                        deferred_ids.push(id);
                    }
                    return LaneOutcome {
                        completed_ids,
                        deferred_ids,
                        failed,
                    };
                }
            };

            let mut iter = lane.into_iter();
            while let Some((update_id, item)) = iter.next() {
                match run_one(update_id, item).await {
                    Ok(true) => completed_ids.push(update_id),
                    Ok(false) => {
                        // Update no longer fits concurrent run; defer this and remaining for this user.
                        deferred_ids.push(update_id);
                        for (rem_id, _) in iter {
                            deferred_ids.push(rem_id);
                        }
                        break;
                    }
                    Err(err) => {
                        failed = Some((update_id, err));
                        break;
                    }
                }
            }

            LaneOutcome {
                completed_ids,
                deferred_ids,
                failed,
            }
        }));
    }

    let mut outcomes = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok(outcome) = handle.await {
            outcomes.push(outcome);
        }
    }

    (
        outcomes,
        InterleaveStats {
            user_lanes: lane_count,
            total_items,
            elapsed: started.elapsed(),
        },
    )
}

/// Groups a slice of `(user_id, item)` into per-user FIFO lanes while preserving first-seen user order.
#[must_use]
pub fn group_by_user_preserving_order<T>(items: Vec<(i64, i64, T)>) -> Vec<Vec<(i64, T)>> {
    let mut index_by_user: HashMap<i64, usize> = HashMap::new();
    let mut lanes: Vec<Vec<(i64, T)>> = Vec::new();
    for (user_id, update_id, item) in items {
        if let Some(&idx) = index_by_user.get(&user_id) {
            if let Some(lane) = lanes.get_mut(idx) {
                lane.push((update_id, item));
            }
        } else {
            let idx = lanes.len();
            index_by_user.insert(user_id, idx);
            lanes.push(vec![(update_id, item)]);
        }
    }
    lanes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn polling_backoff_grows_exponentially_and_caps_at_60s() {
        let mut backoff = TelegramPollingBackoff::new();
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(8));
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(16));
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(32));
        assert_eq!(backoff.next_delay(false, None), Duration::from_secs(60));
        assert_eq!(
            backoff.next_delay(false, Some(Duration::from_secs(90))),
            Duration::from_secs(90)
        );
        assert_eq!(backoff.next_delay(true, None), Duration::ZERO);
    }

    #[test]
    fn failure_tracker_skips_only_after_attempts_and_window() {
        let mut tracker = UpdateFailureTracker::default();
        let t0 = Instant::now();
        assert!(!tracker.record_failure(100, t0));
        assert!(!tracker.record_failure(100, t0 + Duration::from_secs(10)));
        assert!(!tracker.record_failure(100, t0 + Duration::from_secs(60)));
        assert!(tracker.record_failure(100, t0 + Duration::from_secs(120)));
        assert!(!tracker.record_failure(101, t0 + Duration::from_secs(125)));
    }

    #[test]
    fn failure_tracker_reset_if_matching_preserves_other_failing_updates() {
        let mut tracker = UpdateFailureTracker::default();
        let t0 = Instant::now();
        assert!(!tracker.record_failure(100, t0));
        assert!(!tracker.record_failure(100, t0 + Duration::from_secs(30)));
        assert_eq!(tracker.attempts(), 2);

        // Concurrent user's unrelated update succeeds -> must NOT wipe update 100's counter.
        tracker.reset_if_matching(101);
        assert_eq!(tracker.attempts(), 2);
        assert!(!tracker.record_failure(100, t0 + Duration::from_secs(90)));
        assert!(tracker.record_failure(100, t0 + Duration::from_secs(120)));

        // Matching update succeeds -> resets counter.
        tracker.reset_if_matching(100);
        assert_eq!(tracker.attempts(), 0);
    }

    #[test]
    fn failure_tracker_tracks_multiple_failing_updates_independently_and_prunes() {
        let mut tracker = UpdateFailureTracker::default();
        let t0 = Instant::now();

        // Two distinct failing updates in the same batch must NOT reset each other.
        for i in 0..3 {
            let t = t0 + Duration::from_secs(i * 30);
            assert!(!tracker.record_failure(200, t));
            assert!(!tracker.record_failure(201, t));
        }
        assert_eq!(tracker.attempts(), 3);

        // Both reach the skip threshold independently on attempt 4 once min age (120s) elapses.
        let t3 = t0 + Duration::from_secs(120);
        assert!(tracker.record_failure(200, t3));
        assert!(tracker.record_failure(201, t3));

        // Resetting 200 leaves 201 intact until pruned.
        tracker.reset_if_matching(200);
        assert_eq!(tracker.attempts(), 4);
        tracker.prune_up_to(201);
        assert_eq!(tracker.attempts(), 0);
    }

    #[tokio::test]
    async fn local_set_lanes_interleave_across_users_and_preserve_per_user_fifo() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let trace = Rc::new(RefCell::new(Vec::<(i64, i64)>::new()));
                let lanes = group_by_user_preserving_order(vec![
                    (1, 10, "u1-a"),
                    (2, 11, "u2-a"),
                    (1, 12, "u1-b"),
                    (2, 13, "u2-b"),
                ]);
                let trace_ref = Rc::clone(&trace);
                let (outcomes, stats) = run_user_lanes_locally(lanes, 4, move |id, label| {
                    let t = Rc::clone(&trace_ref);
                    async move {
                        let user = if label.starts_with("u1") { 1 } else { 2 };
                        t.borrow_mut().push((user, id));
                        tokio::task::yield_now().await;
                        Ok::<bool, &'static str>(true)
                    }
                })
                .await;

                assert_eq!(stats.user_lanes, 2);
                assert_eq!(stats.total_items, 4);
                assert_eq!(outcomes.len(), 2);
                assert_eq!(outcomes[0].completed_ids, vec![10, 12]);
                assert_eq!(outcomes[1].completed_ids, vec![11, 13]);

                // Per-user order is strictly preserved even when interleaved across yields.
                let events = trace.borrow();
                let u1: Vec<i64> = events
                    .iter()
                    .filter(|(u, _)| *u == 1)
                    .map(|(_, i)| *i)
                    .collect();
                let u2: Vec<i64> = events
                    .iter()
                    .filter(|(u, _)| *u == 2)
                    .map(|(_, i)| *i)
                    .collect();
                assert_eq!(u1, vec![10, 12]);
                assert_eq!(u2, vec![11, 13]);
            })
            .await;
    }
}
