use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::clock::{Clock, SystemClock};
use crate::telegram::client::{is_rate_limited, read_result_retry_after};
use crate::telegram::types::{publication_superseded_result, TelegramApiResult};

/// Callback checking whether a `(bot_key, chat_id)` recipient is already locally suppressed.
pub type RecipientFailureCheck = Arc<dyn Fn(&str, &str) -> Option<TelegramApiResult> + Send + Sync>;

/// Error returned when a queued photo send without a `can_send` guard is canceled by caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Photo delivery canceled.")]
pub struct PhotoDeliveryCanceled;

struct ChatGate {
    semaphore: Arc<Semaphore>,
    users: usize,
}

struct ChatGateGuard<'a> {
    chats: &'a Mutex<HashMap<String, ChatGate>>,
    key: String,
}

impl Drop for ChatGateGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.chats.lock();
        if let Some(gate) = map.get_mut(&self.key) {
            gate.users = gate.users.saturating_sub(1);
            if gate.users == 0 {
                map.remove(&self.key);
            }
        }
    }
}

/// Bounds photo transport concurrency independently of rendering and preserves FIFO order
/// within each `(bot_key, chat_id)` pair WITHOUT holding a global sender slot while waiting.
///
/// Faithfully ports `TelegramPhotoDeliveryQueue.cs`:
/// - `concurrency`: clamped `[1, 16]` (default 4).
/// - `capacity`: clamped `[concurrency, 4096]` (default 128).
/// - Exact acquisition order: `capacity` -> per-chat FIFO -> cooldown -> global `senders` -> cooldown.
/// - Checks recipient block registry before capacity, after per-chat wait, and after sender wait.
/// - Runs optional `can_send` superseding check right before HTTP transport.
/// - Pre-transport cancellation when `can_send` is provided returns `409 publication_superseded`.
/// - Records per-bot 429 cooldowns (default 30s, clamped `[1s, 3600s]`).
pub struct TelegramPhotoDeliveryQueue {
    capacity: Arc<Semaphore>,
    senders: Arc<Semaphore>,
    chats: Mutex<HashMap<String, ChatGate>>,
    cooldowns: DashMap<String, DateTime<Utc>>,
    recipient_failure: Option<RecipientFailureCheck>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for TelegramPhotoDeliveryQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramPhotoDeliveryQueue")
            .field("available_capacity", &self.capacity.available_permits())
            .field("available_senders", &self.senders.available_permits())
            .field("active_chats", &self.chats.lock().len())
            .finish()
    }
}

impl TelegramPhotoDeliveryQueue {
    pub fn new(
        concurrency: usize,
        capacity: usize,
        recipient_failure: Option<RecipientFailureCheck>,
    ) -> Self {
        Self::with_clock(
            concurrency,
            capacity,
            recipient_failure,
            SystemClock::shared(),
        )
    }

    pub fn with_clock(
        concurrency: usize,
        capacity: usize,
        recipient_failure: Option<RecipientFailureCheck>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let clamped_concurrency = concurrency.clamp(1, 16);
        let clamped_capacity = capacity.clamp(clamped_concurrency, 4096);
        Self {
            capacity: Arc::new(Semaphore::new(clamped_capacity)),
            senders: Arc::new(Semaphore::new(clamped_concurrency)),
            chats: Mutex::new(HashMap::new()),
            cooldowns: DashMap::new(),
            recipient_failure,
            clock,
        }
    }

    /// Executes a photo send through capacity, per-chat FIFO, cooldown, and global sender gates.
    pub async fn execute<FSend, FutSend, FCan, FutCan>(
        &self,
        bot_key: &str,
        chat: &str,
        send: FSend,
        can_send: Option<FCan>,
        cancel: CancellationToken,
    ) -> Result<TelegramApiResult, PhotoDeliveryCanceled>
    where
        FSend: FnOnce(CancellationToken) -> FutSend,
        FutSend: Future<Output = Result<TelegramApiResult, PhotoDeliveryCanceled>>,
        FCan: FnOnce(CancellationToken) -> FutCan,
        FutCan: Future<Output = Result<bool, PhotoDeliveryCanceled>>,
    {
        if let Some(blocked) = self.check_recipient_failure(bot_key, chat) {
            return Ok(blocked);
        }

        let has_guard = can_send.is_some();

        let _capacity_permit = match acquire_cancellable(&self.capacity, &cancel).await {
            Ok(permit) => permit,
            Err(PhotoDeliveryCanceled) => {
                return if has_guard {
                    Ok(publication_superseded_result())
                } else {
                    Err(PhotoDeliveryCanceled)
                };
            }
        };

        let key = format!("{bot_key}:{chat}");
        let chat_semaphore = {
            let mut map = self.chats.lock();
            let entry = map.entry(key.clone()).or_insert_with(|| ChatGate {
                semaphore: Arc::new(Semaphore::new(1)),
                users: 0,
            });
            entry.users = entry.users.saturating_add(1);
            Arc::clone(&entry.semaphore)
        };
        let _chat_ref = ChatGateGuard {
            chats: &self.chats,
            key,
        };

        // A busy chat MUST NOT occupy a global sender slot while waiting for its own predecessor.
        let _chat_permit = match acquire_cancellable(&chat_semaphore, &cancel).await {
            Ok(permit) => permit,
            Err(PhotoDeliveryCanceled) => {
                return if has_guard {
                    Ok(publication_superseded_result())
                } else {
                    Err(PhotoDeliveryCanceled)
                };
            }
        };

        if let Some(blocked) = self.check_recipient_failure(bot_key, chat) {
            return Ok(blocked);
        }

        if self.wait_for_cooldown(bot_key, &cancel).await.is_err() {
            return if has_guard {
                Ok(publication_superseded_result())
            } else {
                Err(PhotoDeliveryCanceled)
            };
        }

        let _sender_permit = match acquire_cancellable(&self.senders, &cancel).await {
            Ok(permit) => permit,
            Err(PhotoDeliveryCanceled) => {
                return if has_guard {
                    Ok(publication_superseded_result())
                } else {
                    Err(PhotoDeliveryCanceled)
                };
            }
        };

        if self.wait_for_cooldown(bot_key, &cancel).await.is_err() {
            return if has_guard {
                Ok(publication_superseded_result())
            } else {
                Err(PhotoDeliveryCanceled)
            };
        }

        if let Some(blocked) = self.check_recipient_failure(bot_key, chat) {
            return Ok(blocked);
        }

        if let Some(guard_fn) = can_send {
            match guard_fn(cancel.clone()).await {
                Ok(true) => {}
                Ok(false) | Err(PhotoDeliveryCanceled) => {
                    return Ok(publication_superseded_result());
                }
            }
        }

        // Transport is now starting; any cancellation from here propagates directly to caller.
        let result = send(cancel).await?;

        if is_rate_limited(&result) {
            let delay = read_result_retry_after(&result).unwrap_or(Duration::from_secs(30));
            let clamped = Duration::from_secs_f64(delay.as_secs_f64().clamp(1.0, 3600.0));
            let retry_at = chrono::Duration::from_std(clamped)
                .ok()
                .and_then(|d| self.clock.now_utc().checked_add_signed(d))
                .unwrap_or(DateTime::<Utc>::MAX_UTC);
            self.cooldowns
                .entry(bot_key.to_owned())
                .and_modify(|current| {
                    if retry_at > *current {
                        *current = retry_at;
                    }
                })
                .or_insert(retry_at);
        }

        Ok(result)
    }

    fn check_recipient_failure(&self, bot_key: &str, chat: &str) -> Option<TelegramApiResult> {
        self.recipient_failure
            .as_ref()
            .and_then(|check| check(bot_key, chat))
    }

    async fn wait_for_cooldown(
        &self,
        bot_key: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PhotoDeliveryCanceled> {
        loop {
            let until = match self.cooldowns.get(bot_key) {
                Some(entry) => *entry.value(),
                None => return Ok(()),
            };
            let now = self.clock.now_utc();
            if until <= now {
                return Ok(());
            }
            let remaining = (until - now).to_std().unwrap_or(Duration::ZERO);
            if remaining.is_zero() {
                return Ok(());
            }
            self.clock
                .sleep(remaining, cancel.clone())
                .await
                .map_err(|_| PhotoDeliveryCanceled)?;
        }
    }
}

async fn acquire_cancellable(
    sem: &Arc<Semaphore>,
    cancel: &CancellationToken,
) -> Result<tokio::sync::OwnedSemaphorePermit, PhotoDeliveryCanceled> {
    if cancel.is_cancelled() {
        return Err(PhotoDeliveryCanceled);
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(PhotoDeliveryCanceled),
        res = Arc::clone(sem).acquire_owned() => res.map_err(|_| PhotoDeliveryCanceled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn busy_chat_preserves_fifo_while_other_chat_uses_free_sender() {
        let queue = Arc::new(TelegramPhotoDeliveryQueue::new(2, 8, None));
        let first_entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let other_entered = Arc::new(Notify::new());
        let second_entered = Arc::new(AtomicBool::new(false));

        let q1 = Arc::clone(&queue);
        let fe = Arc::clone(&first_entered);
        let rel = Arc::clone(&release);
        let first = tokio::spawn(async move {
            q1.execute(
                "bot",
                "one",
                move |_| async move {
                    fe.notify_one();
                    rel.notified().await;
                    Ok(TelegramApiResult::ok(Some(200), Some(1), None))
                },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                CancellationToken::new(),
            )
            .await
        });

        first_entered.notified().await;

        let q2 = Arc::clone(&queue);
        let se = Arc::clone(&second_entered);
        let second = tokio::spawn(async move {
            q2.execute(
                "bot",
                "one",
                move |_| async move {
                    se.store(true, Ordering::SeqCst);
                    Ok(TelegramApiResult::ok(Some(200), Some(2), None))
                },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                CancellationToken::new(),
            )
            .await
        });

        let q3 = Arc::clone(&queue);
        let oe = Arc::clone(&other_entered);
        let other = tokio::spawn(async move {
            q3.execute(
                "bot",
                "two",
                move |_| async move {
                    oe.notify_one();
                    Ok(TelegramApiResult::ok(Some(200), Some(3), None))
                },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                CancellationToken::new(),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(3), other_entered.notified())
            .await
            .unwrap();
        assert!(!second_entered.load(Ordering::SeqCst));

        release.notify_one();
        let (r1, r2, r3) = tokio::join!(first, second, other);
        assert!(r1.unwrap().unwrap().success);
        assert!(r2.unwrap().unwrap().success);
        assert!(r3.unwrap().unwrap().success);
        assert!(second_entered.load(Ordering::SeqCst));
        assert_eq!(queue.chats.lock().len(), 0);
    }

    #[tokio::test]
    async fn rechecks_can_send_after_queue_wait_and_skips_stale_transport() {
        let queue = Arc::new(TelegramPhotoDeliveryQueue::new(1, 8, None));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let q1 = Arc::clone(&queue);
        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let first = tokio::spawn(async move {
            q1.execute(
                "bot",
                "one",
                move |_| async move {
                    e1.notify_one();
                    r1.notified().await;
                    Ok(TelegramApiResult::ok(Some(200), Some(1), None))
                },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                CancellationToken::new(),
            )
            .await
        });

        entered.notified().await;

        let current = Arc::new(AtomicBool::new(true));
        let sent = Arc::new(AtomicBool::new(false));
        let q2 = Arc::clone(&queue);
        let cur = Arc::clone(&current);
        let s2 = Arc::clone(&sent);
        let pending = tokio::spawn(async move {
            q2.execute(
                "bot",
                "two",
                move |_| async move {
                    s2.store(true, Ordering::SeqCst);
                    Ok(TelegramApiResult::ok(Some(200), Some(2), None))
                },
                Some(move |_| {
                    let ok = cur.load(Ordering::SeqCst);
                    async move { Ok(ok) }
                }),
                CancellationToken::new(),
            )
            .await
        });

        tokio::task::yield_now().await;
        current.store(false, Ordering::SeqCst);
        release.notify_one();

        let _ = first.await.unwrap().unwrap();
        let pending_res = pending.await.unwrap().unwrap();
        assert_eq!(
            pending_res.error_text.as_deref(),
            Some("publication_superseded")
        );
        assert!(!sent.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancellation_before_transport_returns_superseded_without_leaking_capacity() {
        let queue = Arc::new(TelegramPhotoDeliveryQueue::new(1, 8, None));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let q1 = Arc::clone(&queue);
        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let first = tokio::spawn(async move {
            q1.execute(
                "bot",
                "one",
                move |_| async move {
                    e1.notify_one();
                    r1.notified().await;
                    Ok(TelegramApiResult::ok(Some(200), Some(1), None))
                },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                CancellationToken::new(),
            )
            .await
        });

        entered.notified().await;

        let cancel = CancellationToken::new();
        let sent = Arc::new(AtomicBool::new(false));
        let q2 = Arc::clone(&queue);
        let s2 = Arc::clone(&sent);
        let c2 = cancel.clone();
        let pending = tokio::spawn(async move {
            q2.execute(
                "bot",
                "two",
                move |_| async move {
                    s2.store(true, Ordering::SeqCst);
                    Ok(TelegramApiResult::ok(Some(200), Some(2), None))
                },
                Some(|_| async { Ok(true) }),
                c2,
            )
            .await
        });

        tokio::task::yield_now().await;
        cancel.cancel();

        let res = pending.await.unwrap().unwrap();
        assert_eq!(res.error_text.as_deref(), Some("publication_superseded"));
        assert!(!sent.load(Ordering::SeqCst));

        release.notify_one();
        let _ = first.await.unwrap().unwrap();

        let after = queue
            .execute(
                "bot",
                "two",
                |_| async { Ok(TelegramApiResult::ok(Some(200), Some(3), None)) },
                None::<
                    fn(
                        CancellationToken,
                    )
                        -> std::future::Ready<Result<bool, PhotoDeliveryCanceled>>,
                >,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(after.success);
        assert_eq!(queue.capacity.available_permits(), 8);
        assert_eq!(queue.senders.available_permits(), 1);
    }
}
