use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use http::StatusCode;
use parking_lot::Mutex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::clock::{Clock, SystemClock};
use crate::error::{InvalidArgumentError, SendGateError};
use crate::http_util::parse_retry_after_headers;
use crate::telegram::types::{SendLane, TelegramHttpResponse};

const WINDOW: Duration = Duration::from_secs(1);
const MAX_POLLING_RETRY_AFTER_SECS: u64 = 24 * 60 * 60;
const MIN_GATE_RETRY_AFTER_SECS: f64 = 1.0;
const MAX_GATE_RETRY_AFTER_SECS: f64 = 3600.0;

/// Configuration for `TelegramSendGate`.
#[derive(Debug, Clone, Copy)]
pub struct TelegramSendGateConfig {
    /// Total requests allowed per 1-second sliding window per bot (default 28).
    pub requests_per_second: usize,
    /// Slots reserved exclusively for `SendLane::Interactive` replies (default 8).
    pub user_reserve: usize,
    /// Maximum wait a user reply spends on a slowdown or before one retry (default 3s).
    pub user_wait_limit: Duration,
    /// Maximum wait background sending spends on a slowdown or before one retry (default 60s).
    pub background_wait_limit: Duration,
    /// Timeout for form/JSON POST requests (default 15s).
    pub request_timeout: Duration,
    /// Timeout for multipart file uploads (default 60s).
    pub upload_timeout: Duration,
    /// Fallback slowdown when Telegram returns 429 without a `retry_after` (default 5s).
    pub default_slowdown: Duration,
}

impl Default for TelegramSendGateConfig {
    fn default() -> Self {
        Self {
            requests_per_second: 28,
            user_reserve: 8,
            user_wait_limit: Duration::from_secs(3),
            background_wait_limit: Duration::from_secs(60),
            request_timeout: Duration::from_secs(15),
            upload_timeout: Duration::from_secs(60),
            default_slowdown: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Default)]
struct GateState {
    sent: HashMap<String, VecDeque<Duration>>,
    chat_cooldowns: HashMap<(String, String), DateTime<Utc>>,
    background_cooldowns: HashMap<String, DateTime<Utc>>,
}

/// Dual-lane sliding 1-second rate limiter and 429 cooldown gate for Telegram Bot API POST calls.
///
/// Faithfully ports `TelegramSendGate.cs` with an explicit `SendLane` parameter instead of
/// C#'s `AsyncLocal<bool>`:
/// - Sliding 1s window (NOT a refilling burst bucket): never allows more than `requests_per_second`
///   requests in any 1-second window, even immediately after an idle pause.
/// - `SendLane::Background` is capped at `requests_per_second - user_reserve` (default 20/s)
///   so `SendLane::Interactive` always has `user_reserve` (default 8/s) immediately available.
/// - Per-`(bot, chat)` 429 cooldowns apply to both lanes; bot-wide 429 cooldowns apply ONLY to
///   `SendLane::Background`.
/// - Single retry on HTTP 429 ONLY when `attempt == 0 && replayable && retry_after <= wait_limit`.
#[derive(Debug)]
pub struct TelegramSendGate {
    config: TelegramSendGateConfig,
    clock: Arc<dyn Clock>,
    state: Mutex<GateState>,
}

impl Default for TelegramSendGate {
    fn default() -> Self {
        Self {
            config: TelegramSendGateConfig::default(),
            clock: SystemClock::shared(),
            state: Mutex::new(GateState::default()),
        }
    }
}

impl TelegramSendGate {
    pub fn new(config: TelegramSendGateConfig) -> Result<Self, InvalidArgumentError> {
        Self::with_clock(config, SystemClock::shared())
    }

    pub fn with_clock(
        config: TelegramSendGateConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, InvalidArgumentError> {
        if config.requests_per_second < 1 {
            return Err(InvalidArgumentError::new(
                "requests_per_second must be at least 1.",
            ));
        }
        if config.user_reserve >= config.requests_per_second {
            return Err(InvalidArgumentError::new(
                "user_reserve must be strictly less than requests_per_second.",
            ));
        }
        Ok(Self {
            config,
            clock,
            state: Mutex::new(GateState::default()),
        })
    }

    pub fn config(&self) -> TelegramSendGateConfig {
        self.config
    }

    /// Executes a Telegram Bot API POST request through the dual-lane gate.
    pub async fn send<F, Fut, E>(
        &self,
        bot_key: &str,
        chat: Option<&str>,
        lane: SendLane,
        replayable: bool,
        cancel: CancellationToken,
        mut send_fn: F,
    ) -> Result<TelegramHttpResponse, SendGateError<E>>
    where
        F: FnMut(CancellationToken) -> Fut,
        Fut: Future<Output = Result<TelegramHttpResponse, E>>,
    {
        if cancel.is_cancelled() {
            return Err(SendGateError::Canceled);
        }

        let wait_limit = match lane {
            SendLane::Background => self.config.background_wait_limit,
            SendLane::Interactive => self.config.user_wait_limit,
        };
        let timeout_duration = if replayable {
            self.config.request_timeout
        } else {
            self.config.upload_timeout
        };

        let mut not_before: Option<DateTime<Utc>> = None;
        let mut attempt: usize = 0;

        loop {
            self.wait_for_slowdown(bot_key, chat, lane, wait_limit, not_before, cancel.clone())
                .await
                .map_err(|_| SendGateError::Canceled)?;
            self.wait_for_request_slot(bot_key, lane, cancel.clone())
                .await
                .map_err(|_| SendGateError::Canceled)?;

            let deadline_cancel = cancel.child_token();
            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    deadline_cancel.cancel();
                    return Err(SendGateError::Canceled);
                }
                res = tokio::time::timeout(timeout_duration, send_fn(deadline_cancel.clone())) => {
                    match res {
                        Ok(Ok(resp)) => resp,
                        Ok(Err(err)) => {
                            if cancel.is_cancelled() {
                                return Err(SendGateError::Canceled);
                            }
                            return Err(SendGateError::Transport(err));
                        }
                        Err(_elapsed) => {
                            deadline_cancel.cancel();
                            if cancel.is_cancelled() {
                                return Err(SendGateError::Canceled);
                            }
                            return Err(SendGateError::Timeout);
                        }
                    }
                }
            };

            if response.status != StatusCode::TOO_MANY_REQUESTS {
                return Ok(response);
            }

            let raw_retry = read_response_retry_after(&response, self.clock.now_utc())
                .unwrap_or(self.config.default_slowdown);
            let clamped_secs = raw_retry
                .as_secs_f64()
                .clamp(MIN_GATE_RETRY_AFTER_SECS, MAX_GATE_RETRY_AFTER_SECS);
            let retry_after = Duration::from_secs_f64(clamped_secs);
            not_before = Some(self.remember_slowdown(bot_key, chat, lane, retry_after));

            // A 429 rejected request was not executed, so one replayable retry cannot duplicate it.
            if attempt > 0 || !replayable || retry_after > wait_limit {
                return Ok(response);
            }
            attempt = attempt.saturating_add(1);
        }
    }

    async fn wait_for_slowdown(
        &self,
        bot_key: &str,
        chat: Option<&str>,
        lane: SendLane,
        wait_limit: Duration,
        not_before: Option<DateTime<Utc>>,
        cancel: CancellationToken,
    ) -> Result<(), ()> {
        let remaining = {
            let state = self.state.lock();
            let now = self.clock.now_utc();
            let mut until = not_before;
            if let Some(chat_id) = chat {
                if let Some(&chat_until) = state
                    .chat_cooldowns
                    .get(&(bot_key.to_owned(), chat_id.to_owned()))
                {
                    if until.is_none_or(|cur| chat_until > cur) {
                        until = Some(chat_until);
                    }
                }
            }
            if lane == SendLane::Background {
                if let Some(&bot_until) = state.background_cooldowns.get(bot_key) {
                    if until.is_none_or(|cur| bot_until > cur) {
                        until = Some(bot_until);
                    }
                }
            }
            match until {
                Some(target) if target > now => (target - now).to_std().unwrap_or(Duration::ZERO),
                _ => Duration::ZERO,
            }
        };

        if remaining.is_zero() {
            return Ok(());
        }
        let delay = remaining.min(wait_limit);
        self.clock.sleep(delay, cancel).await.map_err(|_| ())
    }

    fn remember_slowdown(
        &self,
        bot_key: &str,
        chat: Option<&str>,
        lane: SendLane,
        retry_after: Duration,
    ) -> DateTime<Utc> {
        let mut state = self.state.lock();
        let now = self.clock.now_utc();
        let until = chrono::Duration::from_std(retry_after)
            .ok()
            .and_then(|d| now.checked_add_signed(d))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);

        if state.chat_cooldowns.len() > 256 {
            state.chat_cooldowns.retain(|_, &mut expiry| expiry > now);
        }

        if let Some(chat_id) = chat {
            let key = (bot_key.to_owned(), chat_id.to_owned());
            let entry = state.chat_cooldowns.entry(key).or_insert(until);
            if *entry < until {
                *entry = until;
            }
        }

        // Only background bulk sending slows down the bot as a whole.
        if lane == SendLane::Background {
            let entry = state
                .background_cooldowns
                .entry(bot_key.to_owned())
                .or_insert(until);
            if *entry < until {
                *entry = until;
            }
        }

        until
    }

    async fn wait_for_request_slot(
        &self,
        bot_key: &str,
        lane: SendLane,
        cancel: CancellationToken,
    ) -> Result<(), ()> {
        let limit = match lane {
            SendLane::Background => self
                .config
                .requests_per_second
                .saturating_sub(self.config.user_reserve),
            SendLane::Interactive => self.config.requests_per_second,
        };

        loop {
            if cancel.is_cancelled() {
                return Err(());
            }

            let wait = {
                let mut state = self.state.lock();
                let now = self.clock.monotonic_elapsed_since_origin();
                let sent = state.sent.entry(bot_key.to_owned()).or_default();
                while let Some(&front) = sent.front() {
                    if now.saturating_sub(front) >= WINDOW {
                        sent.pop_front();
                    } else {
                        break;
                    }
                }

                if sent.len() < limit {
                    sent.push_back(now);
                    return Ok(());
                }

                let target_idx = sent.len().saturating_sub(limit);
                let oldest_counted = sent.get(target_idx).copied().unwrap_or(now);
                let elapsed = now.saturating_sub(oldest_counted);
                WINDOW.saturating_sub(elapsed).max(Duration::from_millis(1))
            };

            self.clock
                .sleep(wait, cancel.clone())
                .await
                .map_err(|_| ())?;
        }
    }
}

/// Extracts Telegram's `retry_after` from the JSON response body (`parameters.retry_after`)
/// or the HTTP `Retry-After` header, bounded to `[0, 86400]` seconds (returning `None` if `<= 0`).
pub fn read_response_retry_after(
    response: &TelegramHttpResponse,
    now_utc: DateTime<Utc>,
) -> Option<Duration> {
    let body_doc = serde_json::from_str::<Value>(&response.body).ok();
    let header_delay = parse_retry_after_headers(&response.headers, now_utc);
    read_retry_after_parts(body_doc.as_ref(), header_delay)
}

/// Extracts `retry_after` from a parsed Telegram JSON body and/or HTTP `Retry-After` duration.
pub fn read_retry_after_parts(
    document: Option<&Value>,
    header_delay: Option<Duration>,
) -> Option<Duration> {
    let mut seconds: f64 = 0.0;
    if let Some(val) = document
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("parameters"))
        .and_then(Value::as_object)
        .and_then(|params| params.get("retry_after"))
        .and_then(Value::as_i64)
    {
        if val > 0 {
            let clamped = u64::try_from(val)
                .unwrap_or(MAX_POLLING_RETRY_AFTER_SECS)
                .min(MAX_POLLING_RETRY_AFTER_SECS);
            seconds = clamped as f64;
        }
    }

    if let Some(delay) = header_delay {
        let header_secs = delay.as_secs_f64();
        if header_secs > 0.0 {
            let bounded = header_secs.min(MAX_POLLING_RETRY_AFTER_SECS as f64);
            if bounded > seconds {
                seconds = bounded;
            }
        }
    }

    if seconds > 0.0 {
        Some(Duration::from_secs_f64(seconds))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::test_clock::MockClock;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    fn ok_response() -> TelegramHttpResponse {
        TelegramHttpResponse::new(StatusCode::OK, r#"{"ok":true,"result":true}"#)
    }

    fn too_many_requests(retry_after: i64) -> TelegramHttpResponse {
        TelegramHttpResponse::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                r#"{{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{{"retry_after":{retry_after}}}}}"#
            ),
        )
    }

    fn start_utc() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 21, 12, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn short_flood_wait_is_repeated_once_with_and_without_chat() {
        for chat in [Some("1"), None] {
            let clock = MockClock::new(start_utc());
            let gate = TelegramSendGate::with_clock(
                TelegramSendGateConfig::default(),
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .unwrap();
            let calls = AtomicUsize::new(0);

            let resp = gate
                .send(
                    "bot",
                    chat,
                    SendLane::Interactive,
                    true,
                    CancellationToken::new(),
                    |_| {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        async move {
                            Ok::<_, ()>(if n == 0 {
                                too_many_requests(1)
                            } else {
                                ok_response()
                            })
                        }
                    },
                )
                .await
                .unwrap();

            assert_eq!(resp.status, StatusCode::OK);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(clock.recorded_sleeps(), vec![Duration::from_secs(1)]);
        }
    }

    #[tokio::test]
    async fn second_429_is_returned_to_caller() {
        let clock = MockClock::new(start_utc());
        let gate = TelegramSendGate::with_clock(
            TelegramSendGateConfig::default(),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let calls = AtomicUsize::new(0);

        let resp = gate
            .send(
                "bot",
                Some("1"),
                SendLane::Interactive,
                true,
                CancellationToken::new(),
                |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok::<_, ()>(too_many_requests(1)) }
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(resp.body.contains("retry_after"));
    }

    #[tokio::test]
    async fn non_replayable_or_over_wait_limit_429_is_not_retried() {
        for (replayable, retry_after) in [(true, 3600), (false, 1)] {
            let clock = MockClock::new(start_utc());
            let gate = TelegramSendGate::with_clock(
                TelegramSendGateConfig::default(),
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .unwrap();
            let calls = AtomicUsize::new(0);

            let resp = gate
                .send(
                    "bot",
                    Some("1"),
                    SendLane::Interactive,
                    replayable,
                    CancellationToken::new(),
                    |_| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async move { Ok::<_, ()>(too_many_requests(retry_after)) }
                    },
                )
                .await
                .unwrap();

            assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn background_sending_reserves_slots_for_interactive_replies() {
        let gate = Arc::new(
            TelegramSendGate::new(TelegramSendGateConfig {
                requests_per_second: 4,
                user_reserve: 2,
                ..TelegramSendGateConfig::default()
            })
            .unwrap(),
        );
        let two_sent = Arc::new(Notify::new());
        let bg_count = Arc::new(AtomicUsize::new(0));

        let g = Arc::clone(&gate);
        let notify = Arc::clone(&two_sent);
        let count = Arc::clone(&bg_count);
        let bg_handle = tokio::spawn(async move {
            for _ in 0..3 {
                g.send(
                    "bot",
                    None,
                    SendLane::Background,
                    true,
                    CancellationToken::new(),
                    |_| async { Ok::<_, ()>(ok_response()) },
                )
                .await
                .unwrap();
                if count.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                    notify.notify_one();
                }
            }
        });

        two_sent.notified().await;
        // Two interactive slots remain available immediately while the 3rd background request waits.
        let started = std::time::Instant::now();
        for _ in 0..2 {
            gate.send(
                "bot",
                None,
                SendLane::Interactive,
                true,
                CancellationToken::new(),
                |_| async { Ok::<_, ()>(ok_response()) },
            )
            .await
            .unwrap();
        }
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(bg_count.load(Ordering::SeqCst), 2);

        bg_handle.await.unwrap();
        assert_eq!(bg_count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn sliding_window_prevents_burst_above_limit() {
        let clock = MockClock::new(start_utc());
        let gate = TelegramSendGate::with_clock(
            TelegramSendGateConfig {
                requests_per_second: 10,
                user_reserve: 0,
                ..TelegramSendGateConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        let mut timestamps = Vec::new();
        for _ in 0..25 {
            gate.send(
                "bot",
                None,
                SendLane::Interactive,
                true,
                CancellationToken::new(),
                |_| async move { Ok::<_, String>(ok_response()) },
            )
            .await
            .map(|_| ())
            .ok();
            timestamps.push(clock.monotonic_elapsed_since_origin());
        }

        for idx in 0..15 {
            assert!(
                timestamps[idx + 10].saturating_sub(timestamps[idx]) >= Duration::from_secs(1),
                "Requests {} and {} were {:?} apart",
                idx,
                idx + 10,
                timestamps[idx + 10].saturating_sub(timestamps[idx])
            );
        }
    }

    #[tokio::test]
    async fn background_bot_cooldown_does_not_slow_interactive_other_chat() {
        let clock = MockClock::new(start_utc());
        let gate = TelegramSendGate::with_clock(
            TelegramSendGateConfig::default(),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        // Background request gets 429 for 3600s -> sets chat("1") and bot-wide background cooldown.
        let _ = gate
            .send(
                "bot",
                Some("1"),
                SendLane::Background,
                true,
                CancellationToken::new(),
                |_| async { Ok::<_, ()>(too_many_requests(3600)) },
            )
            .await
            .unwrap();

        // Interactive request to chat "2" must NOT wait for bot-wide background cooldown.
        let _ = gate
            .send(
                "bot",
                Some("2"),
                SendLane::Interactive,
                true,
                CancellationToken::new(),
                |_| async { Ok::<_, ()>(ok_response()) },
            )
            .await
            .unwrap();
        assert!(clock.recorded_sleeps().is_empty());

        // Background request to chat "2" DOES wait (up to background_wait_limit = 60s).
        let _ = gate
            .send(
                "bot",
                Some("2"),
                SendLane::Background,
                true,
                CancellationToken::new(),
                |_| async { Ok::<_, ()>(ok_response()) },
            )
            .await
            .unwrap();
        assert_eq!(clock.recorded_sleeps(), vec![Duration::from_secs(60)]);
    }

    #[tokio::test]
    async fn hanging_request_times_out_and_caller_cancel_is_distinguished() {
        let gate = TelegramSendGate::new(TelegramSendGateConfig {
            request_timeout: Duration::from_millis(50),
            ..TelegramSendGateConfig::default()
        })
        .unwrap();

        let err = gate
            .send(
                "secret-bot-key",
                Some("1"),
                SendLane::Interactive,
                true,
                CancellationToken::new(),
                |_| async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok::<_, String>(ok_response())
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SendGateError::Timeout));
        assert!(!err.to_string().contains("secret-bot-key"));

        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.cancel();
        });
        let err = gate
            .send(
                "bot",
                Some("1"),
                SendLane::Interactive,
                true,
                cancel,
                |_| async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok::<_, ()>(ok_response())
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SendGateError::Canceled));
    }
}
