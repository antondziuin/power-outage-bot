use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::{watch, OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{RenderError, Result};

/// Clock abstraction for deterministic TTL and timeout tests.
pub trait RenderClock: Send + Sync + 'static {
    fn now_utc(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRenderClock;

impl RenderClock for SystemRenderClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[derive(Clone, Debug)]
enum SharedError {
    Cancelled,
    Timeout(String),
    Io(String),
    Validation(String),
    InvalidBounds(String),
    TemplateNotFound(String),
    BrowserUnavailable(String),
    Cdp(String),
    TargetClosed(String),
    Other(String),
}

impl SharedError {
    fn from_render_error(err: &RenderError) -> Self {
        match err {
            RenderError::Cancelled => Self::Cancelled,
            RenderError::Timeout(msg) => Self::Timeout(msg.clone()),
            RenderError::Io(e) => Self::Io(e.to_string()),
            RenderError::Validation(msg) => Self::Validation(msg.clone()),
            RenderError::InvalidBounds(msg) => Self::InvalidBounds(msg.clone()),
            RenderError::TemplateNotFound(msg) => Self::TemplateNotFound(msg.clone()),
            RenderError::BrowserUnavailable(msg) => Self::BrowserUnavailable(msg.clone()),
            RenderError::Cdp(msg) => Self::Cdp(msg.clone()),
            RenderError::TargetClosed(msg) => Self::TargetClosed(msg.clone()),
            other => Self::Other(other.to_string()),
        }
    }

    fn into_render_error(self) -> RenderError {
        match self {
            Self::Cancelled => RenderError::Cancelled,
            Self::Timeout(msg) => RenderError::Timeout(msg),
            Self::Io(msg) => RenderError::Io(std::io::Error::other(msg)),
            Self::Validation(msg) => RenderError::Validation(msg),
            Self::InvalidBounds(msg) => RenderError::InvalidBounds(msg),
            Self::TemplateNotFound(msg) => RenderError::TemplateNotFound(msg),
            Self::BrowserUnavailable(msg) => RenderError::BrowserUnavailable(msg),
            Self::Cdp(msg) => RenderError::Cdp(msg),
            Self::TargetClosed(msg) => RenderError::TargetClosed(msg),
            Self::Other(msg) => RenderError::Cdp(msg),
        }
    }
}

type SharedOutcome = std::result::Result<Bytes, SharedError>;

#[derive(Clone)]
struct CachedImage {
    bytes: Bytes,
    expires_at: DateTime<Utc>,
    access_order: u64,
}

struct PendingWork {
    rx: watch::Receiver<Option<SharedOutcome>>,
    handle: Option<JoinHandle<()>>,
}

struct DayQueueState {
    pending: HashMap<String, PendingWork>,
    cache: HashMap<String, CachedImage>,
    cache_bytes: usize,
    access: u64,
    stopping: bool,
}

struct DayQueueInner {
    state: Mutex<DayQueueState>,
    admission: Arc<Semaphore>,
    workers: Arc<Semaphore>,
    shutdown: CancellationToken,
    maximum_entries: usize,
    maximum_bytes: usize,
    ttl: Duration,
    clock: Arc<dyn RenderClock>,
}

impl DayQueueInner {
    fn purge_expired(&self, state: &mut DayQueueState) {
        let now = self.clock.now_utc();
        let expired: Vec<String> = state
            .cache
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(removed) = state.cache.remove(&key) {
                state.cache_bytes = state.cache_bytes.saturating_sub(removed.bytes.len());
            }
        }
    }

    fn find_existing(&self, state: &mut DayQueueState, key: &str) -> Result<Option<ExistingWork>> {
        if state.stopping {
            return Err(RenderError::QueueClosed);
        }
        self.purge_expired(state);
        if let Some(entry) = state.cache.get_mut(key) {
            state.access = state.access.saturating_add(1);
            entry.access_order = state.access;
            return Ok(Some(ExistingWork::Cached(entry.bytes.clone())));
        }
        if let Some(pending) = state.pending.get(key) {
            return Ok(Some(ExistingWork::InFlight(pending.rx.clone())));
        }
        Ok(None)
    }

    fn insert_cache(&self, state: &mut DayQueueState, key: String, bytes: Bytes) {
        if state.stopping || bytes.len() > self.maximum_bytes {
            return;
        }
        self.purge_expired(state);
        if let Some(old) = state.cache.remove(&key) {
            state.cache_bytes = state.cache_bytes.saturating_sub(old.bytes.len());
        }
        while state.cache.len() >= self.maximum_entries
            || state.cache_bytes.saturating_add(bytes.len()) > self.maximum_bytes
        {
            let Some(oldest_key) = state
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.access_order)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = state.cache.remove(&oldest_key) {
                state.cache_bytes = state.cache_bytes.saturating_sub(removed.bytes.len());
            }
        }
        state.access = state.access.saturating_add(1);
        let ttl_chrono =
            chrono::Duration::from_std(self.ttl).unwrap_or_else(|_| chrono::Duration::minutes(30));
        let len = bytes.len();
        state.cache.insert(
            key,
            CachedImage {
                bytes,
                expires_at: self.clock.now_utc() + ttl_chrono,
                access_order: state.access,
            },
        );
        state.cache_bytes = state.cache_bytes.saturating_add(len);
    }
}

enum ExistingWork {
    Cached(Bytes),
    InFlight(watch::Receiver<Option<SharedOutcome>>),
}

/// Bounded shared render work queue with single-flight deduplication and LRU/byte/TTL PNG cache.
/// Mirrors `DTEK.TelegramChannelOutageBotWorker/Services/DayImageRenderQueue.cs`.
pub struct DayImageRenderQueue {
    inner: Arc<DayQueueInner>,
    dispose_done: OnceCell<()>,
}

impl DayImageRenderQueue {
    pub fn new(
        concurrency: usize,
        capacity: usize,
        maximum_entries: usize,
        maximum_bytes: usize,
        ttl: Duration,
        clock: Option<Arc<dyn RenderClock>>,
    ) -> Result<Self> {
        if concurrency < 1 {
            return Err(RenderError::InvalidOption(
                "concurrency must be at least 1.".to_owned(),
            ));
        }
        if capacity < concurrency {
            return Err(RenderError::InvalidOption(
                "capacity must be >= concurrency.".to_owned(),
            ));
        }
        if maximum_entries < 1 {
            return Err(RenderError::InvalidOption(
                "maximum_entries must be at least 1.".to_owned(),
            ));
        }
        if maximum_bytes < 1 {
            return Err(RenderError::InvalidOption(
                "maximum_bytes must be at least 1.".to_owned(),
            ));
        }
        if ttl.is_zero() {
            return Err(RenderError::InvalidOption(
                "ttl must be positive.".to_owned(),
            ));
        }
        Ok(Self {
            inner: Arc::new(DayQueueInner {
                state: Mutex::new(DayQueueState {
                    pending: HashMap::new(),
                    cache: HashMap::new(),
                    cache_bytes: 0,
                    access: 0,
                    stopping: false,
                }),
                admission: Arc::new(Semaphore::new(capacity)),
                workers: Arc::new(Semaphore::new(concurrency)),
                shutdown: CancellationToken::new(),
                maximum_entries,
                maximum_bytes,
                ttl,
                clock: clock.unwrap_or_else(|| Arc::new(SystemRenderClock)),
            }),
            dispose_done: OnceCell::new(),
        })
    }

    pub async fn render<F, Fut>(
        &self,
        key: &str,
        timeout: Duration,
        cancel: CancellationToken,
        render_fn: F,
    ) -> Result<Vec<u8>>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        if key.trim().is_empty() {
            return Err(RenderError::InvalidOption(
                "Render cache key cannot be empty.".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let started = Instant::now();
        let existing = {
            let mut guard = self.inner.state.lock();
            self.inner.find_existing(&mut guard, key)?
        };
        if let Some(work) = existing {
            return match work {
                ExistingWork::Cached(bytes) => Ok(bytes.to_vec()),
                ExistingWork::InFlight(rx) => {
                    wait_for_shared(rx, timeout, started, cancel, &self.inner.shutdown).await
                }
            };
        }

        // Acquire admission permit bounded by caller deadline, cancel, and shutdown.
        let permit = acquire_with_deadline(
            Arc::clone(&self.inner.admission),
            timeout,
            started,
            cancel.clone(),
            &self.inner.shutdown,
        )
        .await?;

        let (rx, spawned) = {
            let mut guard = self.inner.state.lock();
            match self.inner.find_existing(&mut guard, key) {
                Ok(Some(ExistingWork::Cached(bytes))) => {
                    drop(guard);
                    drop(permit);
                    return Ok(bytes.to_vec());
                }
                Ok(Some(ExistingWork::InFlight(rx))) => {
                    drop(guard);
                    drop(permit);
                    (rx, false)
                }
                Ok(None) => {
                    let (tx, rx) = watch::channel(None);
                    let inner = Arc::clone(&self.inner);
                    let key_owned = key.to_owned();
                    let rx_clone = rx.clone();
                    let handle = tokio::spawn(async move {
                        run_day_work(inner, key_owned, tx, render_fn, timeout, started, permit)
                            .await;
                    });
                    guard.pending.insert(
                        key.to_owned(),
                        PendingWork {
                            rx: rx_clone,
                            handle: Some(handle),
                        },
                    );
                    (rx, true)
                }
                Err(err) => {
                    drop(guard);
                    drop(permit);
                    return Err(err);
                }
            }
        };
        let _ = spawned;
        wait_for_shared(rx, timeout, started, cancel, &self.inner.shutdown).await
    }

    pub async fn shutdown(&self) {
        let _ = self
            .dispose_done
            .get_or_init(|| async {
                self.inner.shutdown.cancel();
                let handles: Vec<JoinHandle<()>> = {
                    let mut guard = self.inner.state.lock();
                    guard.stopping = true;
                    guard.cache.clear();
                    guard.cache_bytes = 0;
                    guard
                        .pending
                        .values_mut()
                        .filter_map(|work| work.handle.take())
                        .collect()
                };
                for handle in handles {
                    let _ = handle.await;
                }
            })
            .await;
    }
}

impl Drop for DayImageRenderQueue {
    fn drop(&mut self) {
        self.inner.shutdown.cancel();
        let mut guard = self.inner.state.lock();
        guard.stopping = true;
        guard.cache.clear();
        guard.cache_bytes = 0;
    }
}

async fn run_day_work<F, Fut>(
    inner: Arc<DayQueueInner>,
    key: String,
    tx: watch::Sender<Option<SharedOutcome>>,
    render_fn: F,
    timeout: Duration,
    started: Instant,
    admission_permit: OwnedSemaphorePermit,
) where
    F: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
{
    let work_token = inner.shutdown.child_token();
    let remaining = timeout.saturating_sub(started.elapsed());
    let outcome: SharedOutcome = if remaining.is_zero() {
        Err(SharedError::Timeout(
            "The image render deadline expired in the queue.".to_owned(),
        ))
    } else {
        let timer_token = work_token.clone();
        let timer_handle = tokio::spawn(async move {
            tokio::time::sleep(remaining).await;
            timer_token.cancel();
        });

        let worker_permit_res = tokio::select! {
            () = work_token.cancelled() => Err(SharedError::Cancelled),
            res = Arc::clone(&inner.workers).acquire_owned() => {
                res.map_err(|_| SharedError::Cancelled)
            }
        };

        let result = match worker_permit_res {
            Ok(worker_permit) => {
                let render_fut = render_fn(work_token.clone());
                tokio::pin!(render_fut);
                let render_res = tokio::select! {
                    res = &mut render_fut => res,
                    () = work_token.cancelled() => {
                        match tokio::time::timeout(Duration::from_secs(3), &mut render_fut).await {
                            Ok(res) => res,
                            Err(_) => Err(RenderError::Cancelled),
                        }
                    }
                };
                drop(worker_permit);
                match render_res {
                    Ok(vec) if !work_token.is_cancelled() => {
                        let bytes = Bytes::from(vec);
                        let mut guard = inner.state.lock();
                        inner.insert_cache(&mut guard, key.clone(), bytes.clone());
                        Ok(bytes)
                    }
                    Ok(_) => Err(SharedError::Cancelled),
                    Err(err) => Err(SharedError::from_render_error(&err)),
                }
            }
            Err(err) => Err(err),
        };
        timer_handle.abort();
        result
    };

    {
        let mut guard = inner.state.lock();
        guard.pending.remove(&key);
    }
    drop(admission_permit);
    let _ = tx.send(Some(outcome));
}

async fn acquire_with_deadline(
    sem: Arc<Semaphore>,
    timeout: Duration,
    started: Instant,
    cancel: CancellationToken,
    shutdown: &CancellationToken,
) -> Result<OwnedSemaphorePermit> {
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(RenderError::Timeout(
            "Render queue admission deadline expired.".to_owned(),
        ));
    }
    tokio::select! {
        () = cancel.cancelled() => Err(RenderError::Cancelled),
        () = shutdown.cancelled() => Err(RenderError::QueueClosed),
        () = tokio::time::sleep(remaining) => Err(RenderError::Timeout(
            "Render queue admission deadline expired.".to_owned(),
        )),
        res = sem.acquire_owned() => res.map_err(|_| RenderError::QueueClosed),
    }
}

async fn wait_for_shared(
    mut rx: watch::Receiver<Option<SharedOutcome>>,
    timeout: Duration,
    started: Instant,
    cancel: CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Vec<u8>> {
    if let Some(outcome) = rx.borrow().clone() {
        return outcome
            .map(|b| b.to_vec())
            .map_err(SharedError::into_render_error);
    }
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(RenderError::Timeout("Render deadline expired.".to_owned()));
    }
    tokio::select! {
        () = cancel.cancelled() => Err(RenderError::Cancelled),
        () = shutdown.cancelled() => Err(RenderError::QueueClosed),
        () = tokio::time::sleep(remaining) => Err(RenderError::Timeout("Render deadline expired.".to_owned())),
        res = rx.wait_for(Option::is_some) => {
            match res {
                Ok(val) => match val.clone() {
                    Some(Ok(bytes)) => Ok(bytes.to_vec()),
                    Some(Err(err)) => Err(err.into_render_error()),
                    None => Err(RenderError::Cancelled),
                },
                Err(_) => Err(RenderError::Cancelled),
            }
        }
    }
}

struct WebAppQueueState {
    pending: HashMap<String, PendingWork>,
    cache: HashMap<String, CachedImage>,
    cache_bytes: usize,
    access_order: u64,
    stopping: bool,
}

struct WebAppQueueInner {
    state: Mutex<WebAppQueueState>,
    slots: Arc<Semaphore>,
    shutdown: CancellationToken,
    maximum_outstanding: usize,
    maximum_cache_entries: usize,
    maximum_cache_bytes: usize,
    cache_ttl: Duration,
    clock: Arc<dyn RenderClock>,
}

impl WebAppQueueInner {
    fn remove_expired(&self, state: &mut WebAppQueueState) {
        let now = self.clock.now_utc();
        let expired: Vec<String> = state
            .cache
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(removed) = state.cache.remove(&key) {
                state.cache_bytes = state.cache_bytes.saturating_sub(removed.bytes.len());
            }
        }
    }
}

/// WebApp render queue: fails fast with [`RenderError::QueueBusy`] when full while still allowing
/// duplicate keys to join in-flight work.
/// Mirrors `DTEK.TelegramAddressWebApp/Services/ScheduleImageRenderQueue.cs`.
pub struct ScheduleImageRenderQueue {
    inner: Arc<WebAppQueueInner>,
    dispose_done: OnceCell<()>,
}

impl ScheduleImageRenderQueue {
    pub fn new(
        clock: Option<Arc<dyn RenderClock>>,
        maximum_concurrency: usize,
        maximum_queued: usize,
        maximum_cache_entries: usize,
        maximum_cache_bytes: usize,
        cache_ttl: Duration,
    ) -> Result<Self> {
        if maximum_concurrency < 1 {
            return Err(RenderError::InvalidOption(
                "maximum_concurrency must be at least 1.".to_owned(),
            ));
        }
        if maximum_cache_entries < 1 {
            return Err(RenderError::InvalidOption(
                "maximum_cache_entries must be at least 1.".to_owned(),
            ));
        }
        if maximum_cache_bytes < 1 {
            return Err(RenderError::InvalidOption(
                "maximum_cache_bytes must be at least 1.".to_owned(),
            ));
        }
        if cache_ttl.is_zero() {
            return Err(RenderError::InvalidOption(
                "cache_ttl must be positive.".to_owned(),
            ));
        }
        let maximum_outstanding = maximum_concurrency
            .checked_add(maximum_queued)
            .ok_or_else(|| RenderError::InvalidOption("Queue capacity overflow.".to_owned()))?;
        Ok(Self {
            inner: Arc::new(WebAppQueueInner {
                state: Mutex::new(WebAppQueueState {
                    pending: HashMap::new(),
                    cache: HashMap::new(),
                    cache_bytes: 0,
                    access_order: 0,
                    stopping: false,
                }),
                slots: Arc::new(Semaphore::new(maximum_concurrency)),
                shutdown: CancellationToken::new(),
                maximum_outstanding,
                maximum_cache_entries,
                maximum_cache_bytes,
                cache_ttl,
                clock: clock.unwrap_or_else(|| Arc::new(SystemRenderClock)),
            }),
            dispose_done: OnceCell::new(),
        })
    }

    pub async fn render<F, Fut>(
        &self,
        key: &str,
        cancel: CancellationToken,
        render_fn: F,
    ) -> Result<Vec<u8>>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        if key.trim().is_empty() {
            return Err(RenderError::InvalidOption(
                "Render cache key cannot be empty.".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }

        let mut rx = {
            let mut guard = self.inner.state.lock();
            if guard.stopping {
                return Err(RenderError::QueueClosed);
            }
            self.inner.remove_expired(&mut guard);
            if guard.cache.contains_key(key) {
                guard.access_order = guard.access_order.saturating_add(1);
                let access = guard.access_order;
                if let Some(cached) = guard.cache.get_mut(key) {
                    cached.access_order = access;
                    return Ok(cached.bytes.to_vec());
                }
            }
            if let Some(existing) = guard.pending.get(key) {
                existing.rx.clone()
            } else {
                if guard.pending.len() >= self.inner.maximum_outstanding {
                    return Err(RenderError::QueueBusy);
                }
                let (tx, rx) = watch::channel(None);
                let inner = Arc::clone(&self.inner);
                let key_owned = key.to_owned();
                let rx_clone = rx.clone();
                let handle = tokio::spawn(async move {
                    run_webapp_work(inner, key_owned, tx, render_fn).await;
                });
                guard.pending.insert(
                    key.to_owned(),
                    PendingWork {
                        rx: rx_clone,
                        handle: Some(handle),
                    },
                );
                rx
            }
        };

        if let Some(outcome) = rx.borrow().clone() {
            return outcome
                .map(|b| b.to_vec())
                .map_err(SharedError::into_render_error);
        }
        tokio::select! {
            () = cancel.cancelled() => Err(RenderError::Cancelled),
            res = rx.wait_for(Option::is_some) => match res {
                Ok(val) => match val.clone() {
                    Some(Ok(bytes)) => Ok(bytes.to_vec()),
                    Some(Err(err)) => Err(err.into_render_error()),
                    None => Err(RenderError::Cancelled),
                },
                Err(_) => Err(RenderError::Cancelled),
            }
        }
    }

    pub async fn shutdown(&self) {
        let _ = self
            .dispose_done
            .get_or_init(|| async {
                self.inner.shutdown.cancel();
                let handles: Vec<JoinHandle<()>> = {
                    let mut guard = self.inner.state.lock();
                    guard.stopping = true;
                    guard.cache.clear();
                    guard.cache_bytes = 0;
                    guard
                        .pending
                        .values_mut()
                        .filter_map(|work| work.handle.take())
                        .collect()
                };
                for handle in handles {
                    let _ = handle.await;
                }
            })
            .await;
    }
}

impl Drop for ScheduleImageRenderQueue {
    fn drop(&mut self) {
        self.inner.shutdown.cancel();
        let mut guard = self.inner.state.lock();
        guard.stopping = true;
        guard.cache.clear();
        guard.cache_bytes = 0;
    }
}

async fn run_webapp_work<F, Fut>(
    inner: Arc<WebAppQueueInner>,
    key: String,
    tx: watch::Sender<Option<SharedOutcome>>,
    render_fn: F,
) where
    F: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
{
    let shutdown = inner.shutdown.clone();
    let permit_res = tokio::select! {
        () = shutdown.cancelled() => Err(SharedError::Cancelled),
        res = Arc::clone(&inner.slots).acquire_owned() => res.map_err(|_| SharedError::Cancelled),
    };
    let outcome: SharedOutcome = match permit_res {
        Ok(permit) => {
            if shutdown.is_cancelled() {
                drop(permit);
                Err(SharedError::Cancelled)
            } else {
                let render_fut = render_fn(shutdown.clone());
                tokio::pin!(render_fut);
                let res = tokio::select! {
                    r = &mut render_fut => r,
                    () = shutdown.cancelled() => {
                        match tokio::time::timeout(Duration::from_secs(3), &mut render_fut).await {
                            Ok(r) => r,
                            Err(_) => Err(RenderError::Cancelled),
                        }
                    }
                };
                drop(permit);
                match res {
                    Ok(vec) => {
                        let bytes = Bytes::from(vec);
                        let mut guard = inner.state.lock();
                        if !guard.stopping && bytes.len() <= inner.maximum_cache_bytes {
                            inner.remove_expired(&mut guard);
                            if let Some(old) = guard.cache.remove(&key) {
                                guard.cache_bytes =
                                    guard.cache_bytes.saturating_sub(old.bytes.len());
                            }
                            while guard.cache.len() >= inner.maximum_cache_entries
                                || guard.cache_bytes.saturating_add(bytes.len())
                                    > inner.maximum_cache_bytes
                            {
                                let Some(oldest_key) = guard
                                    .cache
                                    .iter()
                                    .min_by_key(|(_, entry)| entry.access_order)
                                    .map(|(k, _)| k.clone())
                                else {
                                    break;
                                };
                                if let Some(removed) = guard.cache.remove(&oldest_key) {
                                    guard.cache_bytes =
                                        guard.cache_bytes.saturating_sub(removed.bytes.len());
                                }
                            }
                            guard.access_order = guard.access_order.saturating_add(1);
                            let access_order = guard.access_order;
                            let ttl_chrono = chrono::Duration::from_std(inner.cache_ttl)
                                .unwrap_or_else(|_| chrono::Duration::seconds(30));
                            let len = bytes.len();
                            guard.cache.insert(
                                key.clone(),
                                CachedImage {
                                    bytes: bytes.clone(),
                                    expires_at: inner.clock.now_utc() + ttl_chrono,
                                    access_order,
                                },
                            );
                            guard.cache_bytes = guard.cache_bytes.saturating_add(len);
                        }
                        Ok(bytes)
                    }
                    Err(err) => Err(SharedError::from_render_error(&err)),
                }
            }
        }
        Err(err) => Err(err),
    };

    {
        let mut guard = inner.state.lock();
        guard.pending.remove(&key);
    }
    let _ = tx.send(Some(outcome));
}

/// Separates browser resolution/installation budget (10 minutes) from the image render budget.
/// Mirrors `DTEK.TelegramAddressWebApp/Services/BrowserRenderLifecycle.cs`.
pub struct BrowserRenderLifecycle;

impl BrowserRenderLifecycle {
    pub const INSTALLATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

    pub async fn run<I, IFut, R, RFut>(
        install_browser: I,
        render: R,
        render_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>>
    where
        I: FnOnce(CancellationToken) -> IFut,
        IFut: Future<Output = Result<String>>,
        R: FnOnce(String, CancellationToken) -> RFut,
        RFut: Future<Output = Result<Vec<u8>>>,
    {
        Self::run_with_timeouts(
            install_browser,
            render,
            Self::INSTALLATION_TIMEOUT,
            render_timeout,
            cancel,
        )
        .await
    }

    pub async fn run_with_timeouts<I, IFut, R, RFut>(
        install_browser: I,
        render: R,
        install_timeout: Duration,
        render_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>>
    where
        I: FnOnce(CancellationToken) -> IFut,
        IFut: Future<Output = Result<String>>,
        R: FnOnce(String, CancellationToken) -> RFut,
        RFut: Future<Output = Result<Vec<u8>>>,
    {
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }

        let install_token = cancel.child_token();
        let install_timer_token = install_token.clone();
        let install_timer = tokio::spawn(async move {
            tokio::time::sleep(install_timeout).await;
            install_timer_token.cancel();
        });
        let executable = tokio::select! {
            () = install_token.cancelled() => {
                install_timer.abort();
                return Err(if cancel.is_cancelled() {
                    RenderError::Cancelled
                } else {
                    RenderError::Timeout("Browser resolution timed out.".to_owned())
                });
            }
            res = install_browser(install_token.clone()) => {
                install_timer.abort();
                match res {
                    Ok(path) => path,
                    Err(RenderError::Cancelled)
                        if install_token.is_cancelled() && !cancel.is_cancelled() =>
                    {
                        return Err(RenderError::Timeout(
                            "Browser resolution timed out.".to_owned(),
                        ));
                    }
                    Err(err) => return Err(err),
                }
            }
        };
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }

        let render_token = cancel.child_token();
        let render_timer_token = render_token.clone();
        let render_timer = tokio::spawn(async move {
            tokio::time::sleep(render_timeout).await;
            render_timer_token.cancel();
        });
        let render_fut = render(executable, render_token.clone());
        tokio::pin!(render_fut);
        let raw_res = tokio::select! {
            res = &mut render_fut => res,
            () = render_token.cancelled() => {
                match tokio::time::timeout(Duration::from_secs(3), &mut render_fut).await {
                    Ok(res) => res,
                    Err(_) => Err(RenderError::Cancelled),
                }
            }
        };
        render_timer.abort();
        let result = match raw_res {
            Ok(png) => png,
            Err(RenderError::Cancelled)
                if render_token.is_cancelled() && !cancel.is_cancelled() =>
            {
                return Err(RenderError::Timeout(
                    "Browser rendering timed out.".to_owned(),
                ));
            }
            Err(err) => return Err(err),
        };
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        Ok(result)
    }
}
