//! Telegram typing indicator heartbeat for pending assistant answers.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantTypingIndicator.cs`.
//! Sends an immediate `typing` chat action and repeats every 4 seconds until stopped
//! or cancelled. Failures in the typing action never interrupt the answer.

use std::future::Future;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

/// Maintains Telegram's short-lived typing action for one pending answer.
pub struct AssistantTypingIndicator {
    stop: CancellationToken,
    heartbeat: Option<JoinHandle<()>>,
}

impl AssistantTypingIndicator {
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(4);

    /// Starts the typing indicator heartbeat with the default 4-second period.
    pub fn start<F, Fut>(send_typing: F, parent_cancel: CancellationToken) -> Self
    where
        F: FnMut(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self::start_with_interval(send_typing, parent_cancel, Self::DEFAULT_INTERVAL)
    }

    /// Starts the typing indicator heartbeat with a custom tick interval (useful in tests).
    pub fn start_with_interval<F, Fut>(
        mut send_typing: F,
        parent_cancel: CancellationToken,
        period: Duration,
    ) -> Self
    where
        F: FnMut(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let stop = parent_cancel.child_token();
        let loop_token = stop.clone();
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    () = loop_token.cancelled() => break,
                    _ = interval.tick() => {
                        if loop_token.is_cancelled() {
                            break;
                        }
                        let call_tok = loop_token.clone();
                        tokio::select! {
                            biased;
                            () = loop_token.cancelled() => break,
                            () = send_typing(call_tok) => {}
                        }
                    }
                }
            }
        });
        Self {
            stop,
            heartbeat: Some(handle),
        }
    }

    /// Cancels the typing heartbeat and awaits task completion.
    pub async fn stop(mut self) {
        self.stop.cancel();
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for AssistantTypingIndicator {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn sends_immediately_and_repeats_until_stopped() {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let indicator = AssistantTypingIndicator::start_with_interval(
            move |_| {
                let c = Arc::clone(&counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            },
            CancellationToken::new(),
            Duration::from_millis(25),
        );

        tokio::time::sleep(Duration::from_millis(85)).await;
        indicator.stop().await;

        let calls = count.load(Ordering::SeqCst);
        assert!(
            calls >= 2,
            "expected at least 2 typing heartbeats, got {calls}"
        );
    }

    #[tokio::test]
    async fn stops_when_parent_token_cancels() {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let parent = CancellationToken::new();
        let indicator = AssistantTypingIndicator::start_with_interval(
            move |_| {
                let c = Arc::clone(&counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            },
            parent.clone(),
            Duration::from_millis(20),
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        parent.cancel();
        indicator.stop().await;
        let after = count.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(after, count.load(Ordering::SeqCst));
    }
}
