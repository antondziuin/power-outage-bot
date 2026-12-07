use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::task::{waker_ref, ArcWake, AtomicWaker};
use parking_lot::Mutex;

use crate::error::InvalidArgumentError;

/// Statistics captured from one interleaved execution run (for logging/diagnostics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateInterleaveStatistics {
    pub longest_step: Duration,
    pub steps: usize,
}

/// Runs several async work items cooperatively on the calling single task/thread so that ONLY ONE
/// item executes Rust code at any moment, while time spent awaiting I/O overlaps across up to
/// `concurrency` in-flight items.
///
/// Designed for Tokio `LocalSet` single-owner state (`Rc<RefCell<BotState>>` or actor state):
/// - Accepts `!Send` futures directly — no multi-thread data races, no locks held across `.await`.
/// - Supports an optional deterministic `pick(ready_count) -> index` callback so tests can
///   reproducibly explore arbitrary interleavings (matching `UpdateInterleaver.cs`).
/// - Always lets every started item finish before surfacing the first error.
pub struct UpdateInterleaver;

impl UpdateInterleaver {
    /// Runs all work items cooperatively with FIFO ready ordering.
    pub async fn run<'a, F, Fut, E>(
        work: Vec<F>,
        concurrency: usize,
    ) -> Result<UpdateInterleaveStatistics, InterleaveRunError<E>>
    where
        F: FnOnce() -> Fut + 'a,
        Fut: Future<Output = Result<(), E>> + 'a,
    {
        Self::run_with_picker(work, concurrency, None::<fn(usize) -> usize>).await
    }

    /// Runs all work items cooperatively with a custom ready-queue selector `pick(ready_len) -> idx`.
    pub async fn run_with_picker<'a, F, Fut, E, P>(
        work: Vec<F>,
        concurrency: usize,
        pick: Option<P>,
    ) -> Result<UpdateInterleaveStatistics, InterleaveRunError<E>>
    where
        F: FnOnce() -> Fut + 'a,
        Fut: Future<Output = Result<(), E>> + 'a,
        P: FnMut(usize) -> usize + 'a,
    {
        if concurrency < 1 {
            return Err(InterleaveRunError::InvalidArgument(
                InvalidArgumentError::new("Concurrency must be at least 1."),
            ));
        }

        let total = work.len();
        if total == 0 {
            return Ok(UpdateInterleaveStatistics {
                longest_step: Duration::ZERO,
                steps: 0,
            });
        }

        let shared = Arc::new(ReadyQueue {
            parent: AtomicWaker::new(),
            queue: Mutex::new(VecDeque::with_capacity(concurrency.min(total))),
        });

        let batch = CooperativeBatch {
            pending: work.into_iter().collect(),
            active: Vec::with_capacity(concurrency.min(total)),
            concurrency,
            shared,
            pick,
            longest_step: Duration::ZERO,
            steps: 0,
            first_error: None,
        };

        batch.await
    }
}

/// Error returned by `UpdateInterleaver`.
#[derive(Debug, thiserror::Error)]
pub enum InterleaveRunError<E> {
    #[error(transparent)]
    InvalidArgument(#[from] InvalidArgumentError),
    #[error("Interleaved work item failed: {0}")]
    ItemFailed(E),
}

struct ReadyQueue {
    parent: AtomicWaker,
    queue: Mutex<VecDeque<usize>>,
}

struct SlotWaker {
    slot_index: usize,
    queued: AtomicBool,
    shared: Arc<ReadyQueue>,
}

impl SlotWaker {
    fn new(slot_index: usize, shared: Arc<ReadyQueue>) -> Arc<Self> {
        Arc::new(Self {
            slot_index,
            queued: AtomicBool::new(false),
            shared,
        })
    }

    fn mark_ready(&self) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            self.shared.queue.lock().push_back(self.slot_index);
            self.shared.parent.wake();
        }
    }
}

impl ArcWake for SlotWaker {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.mark_ready();
    }
}

type BoxedLocalFuture<'a, E> = Pin<Box<dyn Future<Output = Result<(), E>> + 'a>>;

struct ActiveSlot<'a, E> {
    future: Option<BoxedLocalFuture<'a, E>>,
    waker: Arc<SlotWaker>,
}

struct CooperativeBatch<'a, F, E, P> {
    pending: VecDeque<F>,
    active: Vec<ActiveSlot<'a, E>>,
    concurrency: usize,
    shared: Arc<ReadyQueue>,
    pick: Option<P>,
    longest_step: Duration,
    steps: usize,
    first_error: Option<E>,
}

impl<'a, F, Fut, E, P> Unpin for CooperativeBatch<'a, F, E, P>
where
    F: FnOnce() -> Fut + 'a,
    Fut: Future<Output = Result<(), E>> + 'a,
    P: FnMut(usize) -> usize + 'a,
{
}

impl<'a, F, Fut, E, P> CooperativeBatch<'a, F, E, P>
where
    F: FnOnce() -> Fut + 'a,
    Fut: Future<Output = Result<(), E>> + 'a,
    P: FnMut(usize) -> usize + 'a,
{
    fn fill_slots(&mut self) {
        let active_count = self.active.iter().filter(|s| s.future.is_some()).count();
        let mut to_start = self.concurrency.saturating_sub(active_count);
        while to_start > 0 {
            let Some(factory) = self.pending.pop_front() else {
                break;
            };
            let fut: Pin<Box<dyn Future<Output = Result<(), E>> + 'a>> = Box::pin(factory());
            if let Some((idx, slot)) = self
                .active
                .iter_mut()
                .enumerate()
                .find(|(_, s)| s.future.is_none())
            {
                slot.future = Some(fut);
                let _ = idx;
                slot.waker.mark_ready();
            } else {
                let slot_index = self.active.len();
                let waker = SlotWaker::new(slot_index, Arc::clone(&self.shared));
                waker.mark_ready();
                self.active.push(ActiveSlot {
                    future: Some(fut),
                    waker,
                });
            }
            to_start -= 1;
        }
    }

    fn pop_ready(&mut self) -> Option<usize> {
        let mut queue = self.shared.queue.lock();
        if queue.is_empty() {
            return None;
        }
        let chosen = match &mut self.pick {
            Some(picker) => {
                let len = queue.len();
                let idx = picker(len).min(len.saturating_sub(1));
                queue.remove(idx)
            }
            None => queue.pop_front(),
        };
        drop(queue);
        chosen
    }
}

impl<'a, F, Fut, E, P> Future for CooperativeBatch<'a, F, E, P>
where
    F: FnOnce() -> Fut + 'a,
    Fut: Future<Output = Result<(), E>> + 'a,
    P: FnMut(usize) -> usize + 'a,
{
    type Output = Result<UpdateInterleaveStatistics, InterleaveRunError<E>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.shared.parent.register(cx.waker());
        self.fill_slots();

        loop {
            let Some(slot_index) = self.pop_ready() else {
                let any_active = self.active.iter().any(|s| s.future.is_some());
                if !any_active && self.pending.is_empty() {
                    return match self.first_error.take() {
                        Some(err) => Poll::Ready(Err(InterleaveRunError::ItemFailed(err))),
                        None => Poll::Ready(Ok(UpdateInterleaveStatistics {
                            longest_step: self.longest_step,
                            steps: self.steps,
                        })),
                    };
                }
                return Poll::Pending;
            };

            let Some(slot) = self.active.get_mut(slot_index) else {
                continue;
            };
            // Clear queued flag BEFORE polling so any re-wake during poll (e.g. yield_now)
            // re-enqueues the slot cleanly.
            slot.waker.queued.store(false, Ordering::Release);

            let Some(mut fut) = slot.future.take() else {
                continue;
            };
            let slot_waker = Arc::clone(&slot.waker);
            let waker_ref_handle = waker_ref(&slot_waker);
            let mut sub_cx = Context::from_waker(&waker_ref_handle);

            let started = Instant::now();
            let outcome = fut.as_mut().poll(&mut sub_cx);
            let elapsed = started.elapsed();
            if elapsed > self.longest_step {
                self.longest_step = elapsed;
            }
            self.steps = self.steps.saturating_add(1);

            match outcome {
                Poll::Pending => {
                    if let Some(slot_mut) = self.active.get_mut(slot_index) {
                        slot_mut.future = Some(fut);
                    }
                }
                Poll::Ready(result) => {
                    if let Err(err) = result {
                        if self.first_error.is_none() {
                            self.first_error = Some(err);
                        }
                    }
                    self.fill_slots();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::rc::Rc;
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn only_one_item_executes_at_a_time_and_waits_overlap() {
        let executing = Rc::new(Cell::new(0usize));
        let overlaps = Rc::new(Cell::new(0usize));
        let unsync_counter = Rc::new(Cell::new(0usize));

        let work: Vec<_> = (0..20)
            .map(|_| {
                let executing = Rc::clone(&executing);
                let overlaps = Rc::clone(&overlaps);
                let unsync_counter = Rc::clone(&unsync_counter);
                move || async move {
                    for step in 0..25 {
                        let cur = executing.get() + 1;
                        executing.set(cur);
                        if cur != 1 {
                            overlaps.set(overlaps.get() + 1);
                        }
                        unsync_counter.set(unsync_counter.get() + 1);
                        executing.set(executing.get() - 1);
                        if step % 5 == 0 {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        tokio::task::yield_now().await;
                    }
                    Ok::<(), &'static str>(())
                }
            })
            .collect();

        let started = Instant::now();
        let stats = UpdateInterleaver::run(work, 20).await.unwrap();
        assert_eq!(overlaps.get(), 0);
        assert_eq!(unsync_counter.get(), 20 * 25);
        assert!(stats.steps >= 20 * 25);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn waiting_items_overlap_without_serializing() {
        let started = Instant::now();
        let work: Vec<_> = (0..10)
            .map(|_| {
                || async {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok::<(), ()>(())
                }
            })
            .collect();
        UpdateInterleaver::run(work, 10).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(900));
    }

    #[tokio::test]
    async fn respects_concurrency_cap() {
        let in_progress = Rc::new(Cell::new(0usize));
        let most = Rc::new(Cell::new(0usize));

        let work: Vec<_> = (0..12)
            .map(|_| {
                let in_progress = Rc::clone(&in_progress);
                let most = Rc::clone(&most);
                move || async move {
                    let cur = in_progress.get() + 1;
                    in_progress.set(cur);
                    if cur > most.get() {
                        most.set(cur);
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    in_progress.set(in_progress.get() - 1);
                    Ok::<(), ()>(())
                }
            })
            .collect();

        UpdateInterleaver::run(work, 3).await.unwrap();
        assert_eq!(most.get(), 3);
    }

    #[tokio::test]
    async fn failed_item_is_reported_after_others_finish() {
        let finished = Rc::new(Cell::new(0usize));
        let f1 = Rc::clone(&finished);
        let f2 = Rc::clone(&finished);

        type BoxItem = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<(), &'static str>>>>>;
        let work: Vec<BoxItem> = vec![
            Box::new(move || {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    f1.set(f1.get() + 1);
                    Ok(())
                })
            }),
            Box::new(|| Box::pin(async { Err("at once") })),
            Box::new(|| {
                Box::pin(async {
                    tokio::task::yield_now().await;
                    Err("later")
                })
            }),
            Box::new(move || {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    f2.set(f2.get() + 1);
                    Ok(())
                })
            }),
        ];

        let err = UpdateInterleaver::run(work, 4).await.unwrap_err();
        assert!(matches!(err, InterleaveRunError::ItemFailed("at once")));
        assert_eq!(finished.get(), 2);
    }

    #[tokio::test]
    async fn items_waiting_for_shared_semaphore_do_not_deadlock() {
        let gate = Arc::new(Semaphore::new(1));
        let order = Rc::new(RefCell::new(Vec::new()));

        let work: Vec<_> = (0..5)
            .map(|idx| {
                let gate = Arc::clone(&gate);
                let order = Rc::clone(&order);
                move || async move {
                    let _permit = gate.acquire().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    order.borrow_mut().push(idx);
                    Ok::<(), ()>(())
                }
            })
            .collect();

        UpdateInterleaver::run(work, 5).await.unwrap();
        assert_eq!(order.borrow().len(), 5);
    }

    #[tokio::test]
    async fn deterministic_picker_is_reproducible_and_explores_orders() {
        async fn trace(mut seed: u64) -> String {
            let log = Rc::new(RefCell::new(Vec::<String>::new()));
            let work: Vec<_> = (0..4)
                .map(|item| {
                    let log = Rc::clone(&log);
                    move || async move {
                        for step in 0..4 {
                            log.borrow_mut().push(format!("{item}.{step}"));
                            tokio::task::yield_now().await;
                        }
                        Ok::<(), ()>(())
                    }
                })
                .collect();

            let picker = move |len: usize| -> usize {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                ((seed >> 33) as usize) % len
            };
            UpdateInterleaver::run_with_picker(work, 4, Some(picker))
                .await
                .unwrap();

            let entries = log.borrow();
            for item in 0..4 {
                let item_steps: Vec<&str> = entries
                    .iter()
                    .filter(|e| e.starts_with(&format!("{item}.")))
                    .map(String::as_str)
                    .collect();
                assert_eq!(
                    item_steps,
                    vec![
                        format!("{item}.0"),
                        format!("{item}.1"),
                        format!("{item}.2"),
                        format!("{item}.3"),
                    ]
                );
            }
            entries.join(" ")
        }

        let mut traces = HashSet::new();
        for seed in 0..12u64 {
            let first = trace(seed).await;
            assert_eq!(first, trace(seed).await);
            traces.insert(first);
        }
        assert!(traces.len() > 1);
    }
}
