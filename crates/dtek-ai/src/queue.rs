//! Bounded background request queue with global concurrency cap and per-user FIFO order.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantRequestQueue.cs`.
//! Model I/O runs in the background; completion actions run on the Telegram update loop,
//! which continues to own bot state and navigation.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::AssistantError;

/// Boxed future type for delivery callbacks executed on the caller's loop.
pub type DeliveryCallback =
    Box<dyn FnOnce(CancellationToken) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Boxed future type for background model work returning an optional delivery callback.
pub type AssistantWorkFuture =
    Pin<Box<dyn Future<Output = Result<Option<DeliveryCallback>, AssistantError>> + Send>>;

struct UserWork {
    cancellation: CancellationToken,
    tail: Option<Arc<TaskCompletion>>,
    outstanding: usize,
}

/// Awaitable completion handle shared across multiple waiters (per-user tail + cancel + wait_for_work).
struct TaskCompletion {
    done: Mutex<bool>,
    notify: Notify,
}

impl TaskCompletion {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(false),
            notify: Notify::new(),
        })
    }

    fn mark_done(&self) {
        {
            let mut d = self.done.lock();
            *d = true;
        }
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if *self.done.lock() {
                return;
            }
            notified.await;
        }
    }
}

struct CompletedItem {
    user_id: i64,
    user: Arc<Mutex<UserWork>>,
    cancellation: LinkedToken,
    deliver: DeliveryCallback,
}

struct QueueState {
    users: HashMap<i64, Arc<Mutex<UserWork>>>,
    models: Vec<(u64, Arc<TaskCompletion>)>,
    completed: VecDeque<CompletedItem>,
    outstanding: usize,
    stopped: bool,
    next_task_id: u64,
}

struct QueueInner {
    state: Mutex<QueueState>,
    shutdown: CancellationToken,
    concurrency: Arc<Semaphore>,
    capacity: usize,
    per_user_capacity: usize,
}

/// Runs assistant model calls concurrently across users (default max 4) while preserving
/// strict FIFO order per user without holding a global worker slot while waiting behind
/// the same user's previous call.
#[derive(Clone)]
pub struct AssistantRequestQueue {
    inner: Arc<QueueInner>,
}

impl AssistantRequestQueue {
    pub fn new(concurrency: usize, capacity: usize, per_user_capacity: usize) -> Self {
        let concurrency = concurrency.max(1);
        let capacity = capacity.max(1);
        let per_user_capacity = per_user_capacity.max(1);
        Self {
            inner: Arc::new(QueueInner {
                state: Mutex::new(QueueState {
                    users: HashMap::new(),
                    models: Vec::new(),
                    completed: VecDeque::new(),
                    outstanding: 0,
                    stopped: false,
                    next_task_id: 0,
                }),
                shutdown: CancellationToken::new(),
                concurrency: Arc::new(Semaphore::new(concurrency)),
                capacity,
                per_user_capacity,
            }),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(4, 64, 4)
    }

    pub fn has_pending(&self) -> bool {
        self.inner.state.lock().outstanding > 0
    }

    /// Attempts to enqueue background model `work` for `user_id`.
    /// Returns `Err(AssistantError::Cancelled)` if `caller_cancel` is already cancelled,
    /// `Ok(false)` if stopped or capacity/per-user capacity is full, `Ok(true)` if enqueued.
    pub fn try_enqueue<F>(
        &self,
        user_id: i64,
        work: F,
        caller_cancel: CancellationToken,
    ) -> Result<bool, AssistantError>
    where
        F: FnOnce(CancellationToken) -> AssistantWorkFuture + Send + 'static,
    {
        if caller_cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }

        let (user_arc, previous_tail, request_cancel, task_id, completion) = {
            let mut state = self.inner.state.lock();
            if state.stopped || state.outstanding >= self.inner.capacity {
                return Ok(false);
            }

            let existing = state.users.get(&user_id).cloned();
            let user_arc = match existing {
                Some(ref u) => {
                    let guard = u.lock();
                    if !guard.cancellation.is_cancelled()
                        && guard.outstanding >= self.inner.per_user_capacity
                    {
                        return Ok(false);
                    }
                    if guard.cancellation.is_cancelled() {
                        let predecessor = guard.tail.clone();
                        drop(guard);
                        let fresh = Arc::new(Mutex::new(UserWork {
                            cancellation: CancellationToken::new(),
                            tail: predecessor,
                            outstanding: 0,
                        }));
                        state.users.insert(user_id, Arc::clone(&fresh));
                        fresh
                    } else {
                        drop(guard);
                        Arc::clone(u)
                    }
                }
                None => {
                    let fresh = Arc::new(Mutex::new(UserWork {
                        cancellation: CancellationToken::new(),
                        tail: None,
                        outstanding: 0,
                    }));
                    state.users.insert(user_id, Arc::clone(&fresh));
                    fresh
                }
            };

            let (user_cancel, previous_tail) = {
                let mut u = user_arc.lock();
                u.outstanding += 1;
                (u.cancellation.clone(), u.tail.clone())
            };

            let request_cancel = link_tokens(&self.inner.shutdown, &user_cancel, &caller_cancel);

            state.outstanding += 1;
            state.next_task_id += 1;
            let task_id = state.next_task_id;
            let completion = TaskCompletion::new();
            user_arc.lock().tail = Some(Arc::clone(&completion));
            state.models.push((task_id, Arc::clone(&completion)));

            (user_arc, previous_tail, request_cancel, task_id, completion)
        };

        let inner = Arc::clone(&self.inner);
        let ctx = RequestRunContext {
            inner,
            user_id,
            user_arc,
            previous_tail,
            request_cancel,
            task_id,
            completion,
        };
        let _handle: JoinHandle<()> = tokio::spawn(async move {
            run_request(ctx, work).await;
        });

        Ok(true)
    }

    /// Drains all completed replies and runs their delivery callbacks on the caller's task.
    pub async fn process_completions(&self, caller_cancel: CancellationToken) {
        loop {
            let item = { self.inner.state.lock().completed.pop_front() };
            let Some(item) = item else {
                break;
            };
            let _release_guard = ReleaseGuard {
                inner: Arc::clone(&self.inner),
                user_id: item.user_id,
                user: Arc::clone(&item.user),
                active: true,
            };
            if caller_cancel.is_cancelled() || item.cancellation.token.is_cancelled() {
                continue;
            }
            let delivery_cancel = link_two_tokens(&caller_cancel, &item.cancellation.token);
            let fut = (item.deliver)(delivery_cancel.token.clone());
            fut.await;
            drop(delivery_cancel);
        }
    }

    pub fn cancel_user(&self, user_id: i64) {
        let user = self.inner.state.lock().users.get(&user_id).cloned();
        if let Some(u) = user {
            u.lock().cancellation.cancel();
        }
    }

    pub async fn cancel_user_async(
        &self,
        user_id: i64,
        caller_cancel: CancellationToken,
    ) -> Result<(), AssistantError> {
        let tail = {
            let state = self.inner.state.lock();
            let Some(user) = state.users.get(&user_id) else {
                return Ok(());
            };
            let u = user.lock();
            u.cancellation.cancel();
            u.tail.clone()
        };
        if let Some(tail) = tail {
            tokio::select! {
                () = tail.wait() => Ok(()),
                () = caller_cancel.cancelled() => Err(AssistantError::Cancelled),
            }
        } else {
            Ok(())
        }
    }

    pub async fn wait_for_work(
        &self,
        caller_cancel: CancellationToken,
    ) -> Result<(), AssistantError> {
        let completions: Vec<Arc<TaskCompletion>> = {
            let state = self.inner.state.lock();
            state.models.iter().map(|(_, c)| Arc::clone(c)).collect()
        };
        for c in completions {
            tokio::select! {
                () = c.wait() => {}
                () = caller_cancel.cancelled() => return Err(AssistantError::Cancelled),
            }
        }
        Ok(())
    }

    pub fn stop(&self) {
        let mut state = self.inner.state.lock();
        if state.stopped {
            return;
        }
        state.stopped = true;
        self.inner.shutdown.cancel();
    }

    pub async fn shutdown(&self) {
        self.stop();
        let _ = self.wait_for_work(CancellationToken::new()).await;
        loop {
            let item = { self.inner.state.lock().completed.pop_front() };
            let Some(item) = item else {
                break;
            };
            release_slot(&self.inner, item.user_id, &item.user);
        }
    }
}

struct RequestRunContext {
    inner: Arc<QueueInner>,
    user_id: i64,
    user_arc: Arc<Mutex<UserWork>>,
    previous_tail: Option<Arc<TaskCompletion>>,
    request_cancel: LinkedToken,
    task_id: u64,
    completion: Arc<TaskCompletion>,
}

async fn run_request<F>(ctx: RequestRunContext, work: F)
where
    F: FnOnce(CancellationToken) -> AssistantWorkFuture + Send + 'static,
{
    let RequestRunContext {
        inner,
        user_id,
        user_arc,
        previous_tail,
        request_cancel,
        task_id,
        completion,
    } = ctx;
    let mut release_guard = ReleaseGuard {
        inner: Arc::clone(&inner),
        user_id,
        user: Arc::clone(&user_arc),
        active: true,
    };
    let _task_guard = ModelTaskGuard {
        inner: Arc::clone(&inner),
        task_id,
        completion,
    };

    // Wait for this user's previous model call BEFORE occupying a global worker slot.
    if let Some(prev) = previous_tail {
        prev.wait().await;
    }

    if request_cancel.token.is_cancelled() {
        return;
    }

    let permit = tokio::select! {
        res = inner.concurrency.acquire() => match res {
            Ok(p) => p,
            Err(_) => return,
        },
        () = request_cancel.token.cancelled() => return,
    };

    if request_cancel.token.is_cancelled() {
        drop(permit);
        return;
    }

    let work_result = work(request_cancel.token.clone()).await;
    drop(permit);

    match work_result {
        Ok(Some(deliver)) => {
            if !request_cancel.token.is_cancelled() {
                inner.state.lock().completed.push_back(CompletedItem {
                    user_id,
                    user: user_arc,
                    cancellation: request_cancel,
                    deliver,
                });
                release_guard.active = false;
            }
        }
        Ok(None) => {}
        Err(AssistantError::Cancelled) if request_cancel.token.is_cancelled() => {}
        Err(err) => {
            tracing::warn!(
                failure = ?std::mem::discriminant(&err),
                "Assistant background request failed."
            );
        }
    }
}

struct ReleaseGuard {
    inner: Arc<QueueInner>,
    user_id: i64,
    user: Arc<Mutex<UserWork>>,
    active: bool,
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if self.active {
            release_slot(&self.inner, self.user_id, &self.user);
        }
    }
}

struct ModelTaskGuard {
    inner: Arc<QueueInner>,
    task_id: u64,
    completion: Arc<TaskCompletion>,
}

impl Drop for ModelTaskGuard {
    fn drop(&mut self) {
        {
            let mut state = self.inner.state.lock();
            state.models.retain(|(id, _)| *id != self.task_id);
        }
        self.completion.mark_done();
    }
}

fn release_slot(inner: &QueueInner, user_id: i64, user: &Arc<Mutex<UserWork>>) {
    let mut state = inner.state.lock();
    state.outstanding = state.outstanding.saturating_sub(1);
    let mut u = user.lock();
    u.outstanding = u.outstanding.saturating_sub(1);
    if u.outstanding == 0 {
        drop(u);
        if let Some(current) = state.users.get(&user_id) {
            if Arc::ptr_eq(current, user) {
                state.users.remove(&user_id);
            }
        }
    }
}

struct AbortOnDrop(Option<JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// RAII wrapper around a linked `CancellationToken` that aborts its forwarder task on drop,
/// preventing task leaks when parent tokens remain uncancelled after normal request completion.
#[derive(Clone)]
struct LinkedToken {
    token: CancellationToken,
    _guard: Arc<AbortOnDrop>,
}

fn link_two_tokens(a: &CancellationToken, b: &CancellationToken) -> LinkedToken {
    let linked = CancellationToken::new();
    if a.is_cancelled() || b.is_cancelled() {
        linked.cancel();
        return LinkedToken {
            token: linked,
            _guard: Arc::new(AbortOnDrop(None)),
        };
    }
    let a = a.clone();
    let b = b.clone();
    let out = linked.clone();
    let handle = tokio::spawn(async move {
        tokio::select! {
            () = a.cancelled() => out.cancel(),
            () = b.cancelled() => out.cancel(),
            () = out.cancelled() => {}
        }
    });
    LinkedToken {
        token: linked,
        _guard: Arc::new(AbortOnDrop(Some(handle))),
    }
}

fn link_tokens(a: &CancellationToken, b: &CancellationToken, c: &CancellationToken) -> LinkedToken {
    let linked = CancellationToken::new();
    if a.is_cancelled() || b.is_cancelled() || c.is_cancelled() {
        linked.cancel();
        return LinkedToken {
            token: linked,
            _guard: Arc::new(AbortOnDrop(None)),
        };
    }
    let a = a.clone();
    let b = b.clone();
    let c = c.clone();
    let out = linked.clone();
    let handle = tokio::spawn(async move {
        tokio::select! {
            () = a.cancelled() => out.cancel(),
            () = b.cancelled() => out.cancel(),
            () = c.cancelled() => out.cancel(),
            () = out.cancelled() => {}
        }
    });
    LinkedToken {
        token: linked,
        _guard: Arc::new(AbortOnDrop(Some(handle))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;

    fn reply_cb<F: FnOnce() + Send + 'static>(f: F) -> Option<DeliveryCallback> {
        Some(Box::new(move |_tok| {
            Box::pin(async move {
                f();
            })
        }))
    }

    #[tokio::test]
    async fn slow_user_preserves_own_order_and_leaves_workers_for_another_user() {
        let queue = AssistantRequestQueue::new(2, 64, 4);
        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let release_done = Arc::new(AtomicBool::new(false));
        let (other_tx, other_rx) = oneshot::channel::<()>();
        let second_started = Arc::new(AtomicBool::new(false));
        let replies = Arc::new(Mutex::new(Vec::<i32>::new()));

        {
            let replies = Arc::clone(&replies);
            let release_done = Arc::clone(&release_done);
            assert!(queue
                .try_enqueue(
                    1,
                    move |tok| {
                        Box::pin(async move {
                            let _ = entered_tx.send(());
                            tokio::select! {
                                _ = release_rx => {}
                                () = tok.cancelled() => return Err(AssistantError::Cancelled),
                            }
                            release_done.store(true, Ordering::SeqCst);
                            Ok(reply_cb(move || replies.lock().push(1)))
                        })
                    },
                    CancellationToken::new(),
                )
                .unwrap());
        }

        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();

        {
            let replies = Arc::clone(&replies);
            let release_done = Arc::clone(&release_done);
            let second_started = Arc::clone(&second_started);
            assert!(queue
                .try_enqueue(
                    1,
                    move |_| {
                        Box::pin(async move {
                            assert!(release_done.load(Ordering::SeqCst));
                            second_started.store(true, Ordering::SeqCst);
                            Ok(reply_cb(move || replies.lock().push(2)))
                        })
                    },
                    CancellationToken::new(),
                )
                .unwrap());
        }

        {
            let replies = Arc::clone(&replies);
            assert!(queue
                .try_enqueue(
                    2,
                    move |_| {
                        Box::pin(async move {
                            let _ = other_tx.send(());
                            Ok(reply_cb(move || replies.lock().push(3)))
                        })
                    },
                    CancellationToken::new(),
                )
                .unwrap());
        }

        tokio::time::timeout(Duration::from_secs(5), other_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(!second_started.load(Ordering::SeqCst));
        assert!(replies.lock().is_empty());

        let _ = release_tx.send(());
        tokio::time::timeout(
            Duration::from_secs(5),
            queue.wait_for_work(CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        queue.process_completions(CancellationToken::new()).await;

        let list = replies.lock().clone();
        assert_eq!(3, list.len());
        assert!(list.contains(&3));
        let idx1 = list.iter().position(|&v| v == 1).unwrap();
        let idx2 = list.iter().position(|&v| v == 2).unwrap();
        assert!(idx1 < idx2);
        assert!(!queue.has_pending());
        queue.shutdown().await;
    }

    #[tokio::test]
    async fn capacity_includes_completed_replies_until_consumed() {
        let queue = AssistantRequestQueue::new(4, 2, 1);
        assert!(queue
            .try_enqueue(
                1,
                |_| Box::pin(async { Ok(reply_cb(|| {})) }),
                CancellationToken::new()
            )
            .unwrap());
        queue.wait_for_work(CancellationToken::new()).await.unwrap();
        assert!(!queue
            .try_enqueue(
                1,
                |_| Box::pin(async { Ok(reply_cb(|| {})) }),
                CancellationToken::new()
            )
            .unwrap());
        assert!(queue
            .try_enqueue(
                2,
                |_| Box::pin(async { Ok(reply_cb(|| {})) }),
                CancellationToken::new()
            )
            .unwrap());
        assert!(!queue
            .try_enqueue(
                3,
                |_| Box::pin(async { Ok(reply_cb(|| {})) }),
                CancellationToken::new()
            )
            .unwrap());
        queue.wait_for_work(CancellationToken::new()).await.unwrap();
        queue.process_completions(CancellationToken::new()).await;
        assert!(queue
            .try_enqueue(
                3,
                |_| Box::pin(async { Ok(reply_cb(|| {})) }),
                CancellationToken::new()
            )
            .unwrap());
        queue.shutdown().await;
    }

    #[tokio::test]
    async fn reset_cancels_running_and_queued_and_discards_completed_old_replies() {
        let queue = AssistantRequestQueue::with_defaults();
        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let replied = Arc::new(AtomicBool::new(false));
        let queued_started = Arc::new(AtomicBool::new(false));

        {
            let replied = Arc::clone(&replied);
            assert!(queue
                .try_enqueue(
                    1,
                    move |_| Box::pin(async move {
                        Ok(reply_cb(move || replied.store(true, Ordering::SeqCst)))
                    }),
                    CancellationToken::new(),
                )
                .unwrap());
        }
        queue.wait_for_work(CancellationToken::new()).await.unwrap();

        {
            let cancelled = Arc::clone(&cancelled);
            assert!(queue
                .try_enqueue(
                    1,
                    move |tok| Box::pin(async move {
                        let _ = entered_tx.send(());
                        tok.cancelled().await;
                        cancelled.store(true, Ordering::SeqCst);
                        Err(AssistantError::Cancelled)
                    }),
                    CancellationToken::new(),
                )
                .unwrap());
        }
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();

        {
            let queued_started = Arc::clone(&queued_started);
            let replied = Arc::clone(&replied);
            assert!(queue
                .try_enqueue(
                    1,
                    move |_| Box::pin(async move {
                        queued_started.store(true, Ordering::SeqCst);
                        Ok(reply_cb(move || replied.store(true, Ordering::SeqCst)))
                    }),
                    CancellationToken::new(),
                )
                .unwrap());
        }

        tokio::time::timeout(
            Duration::from_secs(5),
            queue.cancel_user_async(1, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(cancelled.load(Ordering::SeqCst));
        queue.process_completions(CancellationToken::new()).await;
        assert!(!replied.load(Ordering::SeqCst));
        assert!(!queued_started.load(Ordering::SeqCst));
        assert!(!queue.has_pending());

        {
            let replied = Arc::clone(&replied);
            assert!(queue
                .try_enqueue(
                    1,
                    move |_| Box::pin(async move {
                        Ok(reply_cb(move || replied.store(true, Ordering::SeqCst)))
                    }),
                    CancellationToken::new(),
                )
                .unwrap());
        }
        queue.wait_for_work(CancellationToken::new()).await.unwrap();
        queue.process_completions(CancellationToken::new()).await;
        assert!(replied.load(Ordering::SeqCst));
        queue.shutdown().await;
    }

    #[tokio::test]
    async fn model_failures_release_capacity_and_shutdown_joins_work() {
        let queue = AssistantRequestQueue::new(4, 1, 4);
        assert!(queue
            .try_enqueue(
                1,
                |_| Box::pin(async { Err(AssistantError::Protocol) }),
                CancellationToken::new(),
            )
            .unwrap());
        queue.wait_for_work(CancellationToken::new()).await.unwrap();
        assert!(!queue.has_pending());

        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        assert!(queue
            .try_enqueue(
                1,
                move |tok| Box::pin(async move {
                    let _ = entered_tx.send(());
                    tok.cancelled().await;
                    Ok(None)
                }),
                CancellationToken::new(),
            )
            .unwrap());
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), queue.shutdown())
            .await
            .unwrap();
        assert!(!queue.has_pending());
        assert!(!queue
            .try_enqueue(
                2,
                |_| Box::pin(async { Ok(None) }),
                CancellationToken::new()
            )
            .unwrap());
    }

    #[tokio::test]
    async fn linked_tokens_abort_forwarder_tasks_on_drop_without_leaking() {
        let p1 = CancellationToken::new();
        let p2 = CancellationToken::new();
        let p3 = CancellationToken::new();

        let linked3 = link_tokens(&p1, &p2, &p3);
        let linked2 = link_two_tokens(&p1, &p2);
        let abort3 = linked3
            ._guard
            .0
            .as_ref()
            .expect("spawned 3-way forwarder")
            .abort_handle();
        let abort2 = linked2
            ._guard
            .0
            .as_ref()
            .expect("spawned 2-way forwarder")
            .abort_handle();

        // Dropping the guards while parent tokens remain uncancelled MUST abort the forwarder tasks.
        drop(linked3);
        drop(linked2);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            abort3.is_finished(),
            "3-way forwarder task leaked after drop"
        );
        assert!(
            abort2.is_finished(),
            "2-way forwarder task leaked after drop"
        );
    }
}
