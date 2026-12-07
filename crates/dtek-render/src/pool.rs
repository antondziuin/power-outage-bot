use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::{RenderError, Result};

/// Page handle produced by a [`BrowserBackend`].
pub trait PooledPage: Send + Sync + 'static {
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// Abstract headless browser backend so [`HeadlessBrowserPool`] can be tested deterministically
/// without launching a real Chromium process.
pub trait BrowserBackend: Send + Sync + 'static {
    type Page: PooledPage;

    fn is_connected(&self) -> bool;
    fn new_page(&self) -> BoxFuture<'_, Result<Self::Page>>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

type BrowserFactory<B> =
    Arc<dyn Fn(CancellationToken) -> BoxFuture<'static, Result<Arc<B>>> + Send + Sync>;

struct PooledBrowser<B: BrowserBackend> {
    browser: Arc<B>,
    is_leased: bool,
    last_used: Instant,
    closed: AtomicBool,
}

impl<B: BrowserBackend> PooledBrowser<B> {
    fn new(browser: Arc<B>, is_leased: bool) -> Self {
        Self {
            browser,
            is_leased,
            last_used: Instant::now(),
            closed: AtomicBool::new(false),
        }
    }
}

struct PoolState<B: BrowserBackend> {
    browsers: Vec<Arc<Mutex<PooledBrowser<B>>>>,
    disposed: bool,
}

struct PoolInner<B: BrowserBackend> {
    factory: BrowserFactory<B>,
    minimum_ready_browsers: usize,
    idle_timeout: Duration,
    cleanup_interval: Duration,
    state: Mutex<PoolState<B>>,
    creation_lock: AsyncMutex<()>,
    capacity: Arc<Semaphore>,
    shutdown_token: CancellationToken,
}

impl<B: BrowserBackend> PoolInner<B> {
    fn is_disposed(&self) -> bool {
        self.state.lock().disposed
    }

    async fn remove_disconnected_browsers(&self) {
        let disconnected: Vec<Arc<Mutex<PooledBrowser<B>>>> = {
            let mut guard = self.state.lock();
            let mut dead = Vec::new();
            let mut alive = Vec::with_capacity(guard.browsers.len());
            for slot in guard.browsers.drain(..) {
                if !slot.lock().browser.is_connected() {
                    dead.push(slot);
                } else {
                    alive.push(slot);
                }
            }
            guard.browsers = alive;
            dead
        };
        for slot in disconnected {
            close_slot_safe(&slot).await;
        }
    }

    async fn ensure_minimum_ready_browsers(&self, token: &CancellationToken) -> Result<()> {
        let _guard = tokio::select! {
            () = token.cancelled() => return Err(RenderError::Cancelled),
            g = self.creation_lock.lock() => g,
        };
        self.remove_disconnected_browsers().await;
        loop {
            if token.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            {
                let guard = self.state.lock();
                if guard.disposed {
                    return Err(RenderError::QueueClosed);
                }
                if guard.browsers.len() >= self.minimum_ready_browsers {
                    return Ok(());
                }
            }
            let _ = self.create_browser_slot(false, token).await?;
        }
    }

    async fn cleanup_idle_browsers(&self) {
        let expired: Vec<Arc<Mutex<PooledBrowser<B>>>> = {
            let mut guard = self.state.lock();
            let total = guard.browsers.len();
            let max_evict = total.saturating_sub(self.minimum_ready_browsers);
            if max_evict == 0 {
                return;
            }
            let now = Instant::now();
            let mut candidates: Vec<(usize, Instant)> = guard
                .browsers
                .iter()
                .enumerate()
                .filter_map(|(idx, slot)| {
                    let s = slot.lock();
                    if !s.is_leased
                        && now.saturating_duration_since(s.last_used) >= self.idle_timeout
                    {
                        Some((idx, s.last_used))
                    } else {
                        None
                    }
                })
                .collect();
            candidates.sort_by_key(|&(_, last_used)| last_used);
            candidates.truncate(max_evict);
            let mut remove_indices: Vec<usize> = candidates.into_iter().map(|(i, _)| i).collect();
            remove_indices.sort_unstable_by(|a, b| b.cmp(a));
            let mut out = Vec::with_capacity(remove_indices.len());
            for idx in remove_indices {
                if idx < guard.browsers.len() {
                    out.push(guard.browsers.remove(idx));
                }
            }
            out
        };
        for slot in expired {
            close_slot_safe(&slot).await;
        }
    }

    async fn acquire_browser_slot(
        &self,
        token: &CancellationToken,
    ) -> Result<Arc<Mutex<PooledBrowser<B>>>> {
        let _guard = tokio::select! {
            () = token.cancelled() => {
                return Err(if self.is_disposed() {
                    RenderError::QueueClosed
                } else {
                    RenderError::Cancelled
                });
            }
            g = self.creation_lock.lock() => g,
        };

        self.remove_disconnected_browsers().await;

        {
            let guard = self.state.lock();
            if guard.disposed {
                return Err(RenderError::QueueClosed);
            }
            let mut best_slot: Option<(Instant, Arc<Mutex<PooledBrowser<B>>>)> = None;
            for slot in &guard.browsers {
                let s = slot.lock();
                if !s.is_leased {
                    let replace = best_slot
                        .as_ref()
                        .is_none_or(|(best_time, _)| s.last_used < *best_time);
                    if replace {
                        best_slot = Some((s.last_used, Arc::clone(slot)));
                    }
                }
            }
            if let Some((_, free)) = best_slot {
                free.lock().is_leased = true;
                return Ok(free);
            }
        }

        self.create_browser_slot(true, token).await
    }

    async fn create_browser_slot(
        &self,
        leased: bool,
        token: &CancellationToken,
    ) -> Result<Arc<Mutex<PooledBrowser<B>>>> {
        let browser = (self.factory)(token.clone()).await?;
        let slot = Arc::new(Mutex::new(PooledBrowser::new(browser, leased)));
        if token.is_cancelled() {
            close_slot_safe(&slot).await;
            return Err(if self.is_disposed() {
                RenderError::QueueClosed
            } else {
                RenderError::Cancelled
            });
        }
        let added = {
            let mut guard = self.state.lock();
            if guard.disposed {
                false
            } else {
                guard.browsers.push(Arc::clone(&slot));
                true
            }
        };
        if !added {
            close_slot_safe(&slot).await;
            return Err(RenderError::QueueClosed);
        }
        Ok(slot)
    }

    async fn release_browser_slot(&self, slot: &Arc<Mutex<PooledBrowser<B>>>) {
        let should_close = {
            let mut guard = self.state.lock();
            let connected = slot.lock().browser.is_connected();
            if guard.disposed || !connected {
                guard.browsers.retain(|s| !Arc::ptr_eq(s, slot));
                true
            } else {
                if guard.browsers.iter().any(|s| Arc::ptr_eq(s, slot)) {
                    let mut s = slot.lock();
                    s.is_leased = false;
                    s.last_used = Instant::now();
                }
                false
            }
        };
        if should_close {
            close_slot_safe(slot).await;
        }
    }

    async fn remove_and_close_slot(&self, slot: &Arc<Mutex<PooledBrowser<B>>>) {
        {
            let mut guard = self.state.lock();
            guard.browsers.retain(|s| !Arc::ptr_eq(s, slot));
        }
        close_slot_safe(slot).await;
    }
}

async fn close_slot_safe<B: BrowserBackend>(slot: &Arc<Mutex<PooledBrowser<B>>>) {
    let browser = {
        let s = slot.lock();
        if s.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        Arc::clone(&s.browser)
    };
    browser.close().await;
}

/// Bounded pool of reusable headless browser instances with idle eviction and crash recovery.
/// Mirrors `Shared/HeadlessBrowserPool.cs`.
pub struct HeadlessBrowserPool<B: BrowserBackend> {
    inner: Arc<PoolInner<B>>,
    maintenance_handle: Mutex<Option<JoinHandle<()>>>,
    dispose_done: OnceCell<()>,
}

impl<B: BrowserBackend> HeadlessBrowserPool<B> {
    pub fn new<F>(
        factory: F,
        minimum_ready_browsers: usize,
        idle_timeout: Duration,
        cleanup_interval: Duration,
        maximum_browsers: usize,
    ) -> Result<Self>
    where
        F: Fn(CancellationToken) -> BoxFuture<'static, Result<Arc<B>>> + Send + Sync + 'static,
    {
        if maximum_browsers < 1 {
            return Err(RenderError::InvalidOption(
                "maximum_browsers must be at least 1.".to_owned(),
            ));
        }
        let min_ready = minimum_ready_browsers.min(maximum_browsers);
        let idle = if idle_timeout.is_zero() {
            Duration::from_secs(30 * 60)
        } else {
            idle_timeout
        };
        let cleanup = if cleanup_interval.is_zero() {
            Duration::from_secs(2 * 60)
        } else {
            cleanup_interval
        };
        let inner = Arc::new(PoolInner {
            factory: Arc::new(factory),
            minimum_ready_browsers: min_ready,
            idle_timeout: idle,
            cleanup_interval: cleanup,
            state: Mutex::new(PoolState {
                browsers: Vec::new(),
                disposed: false,
            }),
            creation_lock: AsyncMutex::new(()),
            capacity: Arc::new(Semaphore::new(maximum_browsers)),
            shutdown_token: CancellationToken::new(),
        });

        let maintenance_inner = Arc::clone(&inner);
        let handle = tokio::spawn(async move {
            run_maintenance_loop(maintenance_inner).await;
        });

        Ok(Self {
            inner,
            maintenance_handle: Mutex::new(Some(handle)),
            dispose_done: OnceCell::new(),
        })
    }

    pub async fn acquire_page(&self, cancel: CancellationToken) -> Result<PooledPageLease<B>> {
        if self.inner.is_disposed() {
            return Err(RenderError::QueueClosed);
        }
        let linked = self.inner.shutdown_token.child_token();
        let cancel_forwarder = cancel.clone();
        let linked_trigger = linked.clone();
        let forward_task = tokio::spawn(async move {
            cancel_forwarder.cancelled().await;
            linked_trigger.cancel();
        });

        let permit_res = tokio::select! {
            () = linked.cancelled() => Err(if self.inner.is_disposed() {
                RenderError::QueueClosed
            } else {
                RenderError::Cancelled
            }),
            res = Arc::clone(&self.inner.capacity).acquire_owned() => {
                res.map_err(|_| RenderError::QueueClosed)
            }
        };
        let permit = match permit_res {
            Ok(p) => p,
            Err(err) => {
                forward_task.abort();
                return Err(err);
            }
        };

        let slot = match self.inner.acquire_browser_slot(&linked).await {
            Ok(slot) => slot,
            Err(err) => {
                forward_task.abort();
                drop(permit);
                return Err(err);
            }
        };

        let browser = Arc::clone(&slot.lock().browser);
        let page_res = tokio::select! {
            () = linked.cancelled() => Err(if self.inner.is_disposed() {
                RenderError::QueueClosed
            } else {
                RenderError::Cancelled
            }),
            res = browser.new_page() => res,
        };
        forward_task.abort();

        match page_res {
            Ok(page) => {
                if linked.is_cancelled() || self.inner.is_disposed() {
                    page.close().await;
                    self.inner.remove_and_close_slot(&slot).await;
                    drop(permit);
                    return Err(if self.inner.is_disposed() {
                        RenderError::QueueClosed
                    } else {
                        RenderError::Cancelled
                    });
                }
                Ok(PooledPageLease {
                    page: Some(Arc::new(page)),
                    slot: Some(slot),
                    inner: Arc::clone(&self.inner),
                    permit: Some(permit),
                    released: AtomicBool::new(false),
                })
            }
            Err(err) => {
                self.inner.remove_and_close_slot(&slot).await;
                drop(permit);
                Err(err)
            }
        }
    }

    /// Acquires a pooled browser lease without opening a default-context page target
    /// (used by isolated custom/preset template renders).
    pub async fn acquire_browser(&self, cancel: CancellationToken) -> Result<PooledPageLease<B>> {
        if self.inner.is_disposed() {
            return Err(RenderError::QueueClosed);
        }
        let linked = self.inner.shutdown_token.child_token();
        let cancel_forwarder = cancel.clone();
        let linked_trigger = linked.clone();
        let forward_task = tokio::spawn(async move {
            cancel_forwarder.cancelled().await;
            linked_trigger.cancel();
        });

        let permit_res = tokio::select! {
            () = linked.cancelled() => Err(if self.inner.is_disposed() {
                RenderError::QueueClosed
            } else {
                RenderError::Cancelled
            }),
            res = Arc::clone(&self.inner.capacity).acquire_owned() => {
                res.map_err(|_| RenderError::QueueClosed)
            }
        };
        let permit = match permit_res {
            Ok(p) => p,
            Err(err) => {
                forward_task.abort();
                return Err(err);
            }
        };

        let slot = match self.inner.acquire_browser_slot(&linked).await {
            Ok(slot) => slot,
            Err(err) => {
                forward_task.abort();
                drop(permit);
                return Err(err);
            }
        };
        forward_task.abort();

        if linked.is_cancelled() || self.inner.is_disposed() {
            self.inner.release_browser_slot(&slot).await;
            drop(permit);
            return Err(if self.inner.is_disposed() {
                RenderError::QueueClosed
            } else {
                RenderError::Cancelled
            });
        }

        Ok(PooledPageLease {
            page: None,
            slot: Some(slot),
            inner: Arc::clone(&self.inner),
            permit: Some(permit),
            released: AtomicBool::new(false),
        })
    }

    pub async fn shutdown(&self) {
        let _ = self
            .dispose_done
            .get_or_init(|| async {
                {
                    let mut guard = self.inner.state.lock();
                    guard.disposed = true;
                }
                self.inner.shutdown_token.cancel();
                let handle = self.maintenance_handle.lock().take();
                if let Some(h) = handle {
                    if let Err(err) = h.await {
                        debug!(error = %err, "Browser pool maintenance task ended with error.");
                    }
                }
                let _creation = self.inner.creation_lock.lock().await;
                let browsers: Vec<Arc<Mutex<PooledBrowser<B>>>> = {
                    let mut guard = self.inner.state.lock();
                    std::mem::take(&mut guard.browsers)
                };
                for slot in browsers {
                    close_slot_safe(&slot).await;
                }
            })
            .await;
    }
}

impl<B: BrowserBackend> Drop for HeadlessBrowserPool<B> {
    fn drop(&mut self) {
        {
            let mut guard = self.inner.state.lock();
            guard.disposed = true;
        }
        self.inner.shutdown_token.cancel();
        if let Some(handle) = self.maintenance_handle.lock().take() {
            handle.abort();
        }
    }
}

async fn run_maintenance_loop<B: BrowserBackend>(inner: Arc<PoolInner<B>>) {
    let token = inner.shutdown_token.clone();
    loop {
        if let Err(err) = inner.ensure_minimum_ready_browsers(&token).await {
            if token.is_cancelled() {
                return;
            }
            warn!(error = %err, "Browser pool maintenance warmup failed; retrying on next interval.");
        }
        inner.cleanup_idle_browsers().await;

        tokio::select! {
            () = token.cancelled() => return,
            () = tokio::time::sleep(inner.cleanup_interval) => {}
        }
    }
}

/// Active lease on a pooled browser page. Call [`Self::close`] when done; dropping also
/// schedules asynchronous release so permits and pages are never leaked.
pub struct PooledPageLease<B: BrowserBackend> {
    page: Option<Arc<B::Page>>,
    slot: Option<Arc<Mutex<PooledBrowser<B>>>>,
    inner: Arc<PoolInner<B>>,
    permit: Option<OwnedSemaphorePermit>,
    released: AtomicBool,
}

impl<B: BrowserBackend> PooledPageLease<B> {
    #[must_use]
    pub fn page(&self) -> Option<&B::Page> {
        self.page.as_deref()
    }

    #[must_use]
    pub fn browser(&self) -> Option<Arc<B>> {
        self.slot
            .as_ref()
            .map(|slot| Arc::clone(&slot.lock().browser))
    }

    pub async fn close(mut self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let page = self.page.take();
        let slot = self.slot.take();
        let permit = self.permit.take();
        if let Some(p) = page {
            p.close().await;
        }
        if let Some(s) = slot {
            self.inner.release_browser_slot(&s).await;
        }
        drop(permit);
    }
}

impl<B: BrowserBackend> Drop for PooledPageLease<B> {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let page = self.page.take();
        let slot = self.slot.take();
        let permit = self.permit.take();
        let inner = Arc::clone(&self.inner);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(p) = page {
                    p.close().await;
                }
                if let Some(s) = slot {
                    inner.release_browser_slot(&s).await;
                }
                drop(permit);
            });
        } else {
            drop(permit);
        }
    }
}
