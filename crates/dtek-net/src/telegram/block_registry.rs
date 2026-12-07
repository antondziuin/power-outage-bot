use std::collections::HashMap;
use std::sync::Arc;

use dashmap::DashSet;
use http::StatusCode;
use parking_lot::Mutex;
use serde_json::Value;

use crate::http_util::sha256_upper_hex;
use crate::telegram::types::{TelegramApiResult, TelegramHttpResponse};

/// Canonical synthetic 403 body returned locally for suppressed private recipients.
pub const BLOCKED_BODY: &str =
    r#"{"ok":false,"error_code":403,"description":"Forbidden: bot was blocked by the user"}"#;
/// Canonical synthetic 409 body returned when a stale 403 arrives after recipient re-engagement.
pub const SUPERSEDED_BODY: &str =
    r#"{"ok":false,"error_code":409,"description":"publication_superseded"}"#;

/// Observer notified when a private recipient transitions to blocked for the first time.
pub type BlockedRecipientObserver = Arc<dyn Fn(i64) + Send + Sync>;

/// Tracks definitively blocked/deactivated private Telegram recipients with per-chat
/// generation fencing so delayed 403 responses from pre-re-engagement sends cannot re-block
/// a user who has already sent a new incoming message.
///
/// Faithfully ports `TelegramRecipientBlockRegistry.cs`.
pub struct TelegramRecipientBlockRegistry {
    blocked: DashSet<(String, i64)>,
    generations: Mutex<HashMap<(String, i64), u64>>,
    observers: Mutex<Vec<BlockedRecipientObserver>>,
}

impl std::fmt::Debug for TelegramRecipientBlockRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramRecipientBlockRegistry")
            .field("blocked_count", &self.blocked.len())
            .finish()
    }
}

impl Default for TelegramRecipientBlockRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TelegramRecipientBlockRegistry {
    pub fn new() -> Self {
        Self {
            blocked: DashSet::new(),
            generations: Mutex::new(HashMap::new()),
            observers: Mutex::new(Vec::new()),
        }
    }

    /// Computes the bot isolation key: uppercase SHA-256 hex of UTF-8 bot token bytes.
    pub fn bot_key(token: &str) -> String {
        sha256_upper_hex(token.as_bytes())
    }

    /// Parses a positive private Telegram chat ID (`chat_id > 0`).
    pub fn parse_private_chat(chat: Option<&str>) -> Option<i64> {
        let raw = chat?.trim();
        let id = raw.parse::<i64>().ok()?;
        (id > 0).then_some(id)
    }

    pub fn add_blocked_observer(&self, observer: BlockedRecipientObserver) {
        self.observers.lock().push(observer);
    }

    pub fn is_blocked(&self, token: &str, chat_id: i64) -> bool {
        chat_id > 0 && self.blocked.contains(&(Self::bot_key(token), chat_id))
    }

    pub fn is_blocked_by_bot_key(&self, bot_key: &str, chat_id: i64) -> bool {
        chat_id > 0 && self.blocked.contains(&(bot_key.to_owned(), chat_id))
    }

    /// Restores a previously persisted blocked status without notifying observers.
    pub fn restore(&self, token: &str, chat_id: i64) {
        if chat_id > 0 {
            self.blocked.insert((Self::bot_key(token), chat_id));
        }
    }

    /// Clears a recipient's blocked state upon incoming user activity and advances their
    /// generation counter atomically to fence in-flight older sends.
    pub fn clear(&self, token: &str, chat_id: i64) {
        if chat_id <= 0 {
            return;
        }
        let key = (Self::bot_key(token), chat_id);
        let mut gens = self.generations.lock();
        let entry = gens.entry(key.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        self.blocked.remove(&key);
    }

    /// Returns a synthetic 403 `TelegramApiResult` if `(bot_key, chat)` is a blocked private chat.
    pub fn failure_for_bot_key(&self, bot_key: &str, chat: &str) -> Option<TelegramApiResult> {
        let id = Self::parse_private_chat(Some(chat))?;
        if self.blocked.contains(&(bot_key.to_owned(), id)) {
            Some(Self::blocked_result())
        } else {
            None
        }
    }

    pub fn blocked_result() -> TelegramApiResult {
        TelegramApiResult::failed(
            Some(403),
            Some("Forbidden: bot was blocked by the user".to_owned()),
            Some(BLOCKED_BODY.to_owned()),
            true,
        )
    }

    pub fn rejected_response() -> TelegramHttpResponse {
        TelegramHttpResponse::new(StatusCode::FORBIDDEN, BLOCKED_BODY)
    }

    pub fn superseded_response() -> TelegramHttpResponse {
        TelegramHttpResponse::new(StatusCode::CONFLICT, SUPERSEDED_BODY)
    }

    /// Captures the recipient's current generation before dispatching an HTTP request.
    pub fn capture_generation(&self, token: &str, chat: Option<&str>) -> u64 {
        let Some(id) = Self::parse_private_chat(chat) else {
            return 0;
        };
        let key = (Self::bot_key(token), id);
        self.generations.lock().get(&key).copied().unwrap_or(0)
    }

    /// Checks whether a 403 response body represents a definitive private-recipient block.
    ///
    /// Returns `true` if the response was superseded by a newer `clear()` generation
    /// (caller MUST convert it to `409 publication_superseded`), and `false` otherwise.
    pub fn observe_forbidden(
        &self,
        token: &str,
        chat: Option<&str>,
        body: &str,
        captured_generation: u64,
    ) -> bool {
        let Some(id) = Self::parse_private_chat(chat) else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            return false;
        };
        let Some(obj) = value.as_object() else {
            return false;
        };
        if obj.get("ok").and_then(Value::as_bool) != Some(false) {
            return false;
        }
        if obj.get("error_code").and_then(Value::as_i64) != Some(403) {
            return false;
        }
        let Some(description) = obj.get("description").and_then(Value::as_str) else {
            return false;
        };
        if !is_definitive_private_block_description(description) {
            return false;
        }

        let key = (Self::bot_key(token), id);
        let newly_blocked = {
            let gens = self.generations.lock();
            let current_gen = gens.get(&key).copied().unwrap_or(0);
            if current_gen != captured_generation {
                // Stale 403 from a send started before the user's incoming message.
                return true;
            }
            self.blocked.insert(key)
        };

        if newly_blocked {
            let observers = self.observers.lock().clone();
            for observer in observers {
                observer(id);
            }
        }

        false
    }

    /// Inspects a completed `TelegramHttpResponse` and enforces local suppression / fencing.
    pub fn process_response(
        &self,
        token: &str,
        chat: Option<&str>,
        captured_generation: u64,
        response: TelegramHttpResponse,
    ) -> TelegramHttpResponse {
        if response.status == StatusCode::FORBIDDEN
            && self.observe_forbidden(token, chat, &response.body, captured_generation)
        {
            return Self::superseded_response();
        }
        response
    }
}

fn is_definitive_private_block_description(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    lower.contains("bot was blocked by the user")
        || lower.contains("user is deactivated")
        || lower.contains("user deactivated")
        || description.eq_ignore_ascii_case("USER_DEACTIVATED")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN: &str = "999:PRIVATE_TEST_TOKEN";

    #[test]
    fn definitive_403_blocks_and_notifies_once_until_cleared() {
        let registry = TelegramRecipientBlockRegistry::new();
        let notifications = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notifications);
        registry.add_blocked_observer(Arc::new(move |chat| {
            assert_eq!(chat, 123);
            n.fetch_add(1, Ordering::SeqCst);
        }));

        let gen = registry.capture_generation(TOKEN, Some("123"));
        let superseded = registry.observe_forbidden(
            TOKEN,
            Some("123"),
            r#"{"ok":false,"error_code":403,"description":"Forbidden: user is deactivated"}"#,
            gen,
        );
        assert!(!superseded);
        assert!(registry.is_blocked(TOKEN, 123));
        assert_eq!(notifications.load(Ordering::SeqCst), 1);

        // Second observation for already blocked chat does not re-notify.
        let _ = registry.observe_forbidden(TOKEN, Some("123"), BLOCKED_BODY, gen);
        assert_eq!(notifications.load(Ordering::SeqCst), 1);

        registry.clear(TOKEN, 123);
        assert!(!registry.is_blocked(TOKEN, 123));
    }

    #[test]
    fn stale_403_after_clear_returns_superseded_and_does_not_reblock() {
        let registry = TelegramRecipientBlockRegistry::new();
        let old_gen = registry.capture_generation(TOKEN, Some("123"));

        registry.restore(TOKEN, 123);
        registry.clear(TOKEN, 123);

        let resp = registry.process_response(
            TOKEN,
            Some("123"),
            old_gen,
            TelegramHttpResponse::new(StatusCode::FORBIDDEN, BLOCKED_BODY),
        );
        assert_eq!(resp.status, StatusCode::CONFLICT);
        assert!(resp.body.contains("publication_superseded"));
        assert!(!registry.is_blocked(TOKEN, 123));
    }

    #[test]
    fn unrelated_forbidden_and_groups_never_suppress() {
        let registry = TelegramRecipientBlockRegistry::new();
        for desc in [
            "Forbidden: bot was kicked from the group chat",
            "Forbidden: not enough rights",
            "Forbidden",
        ] {
            let body = format!(r#"{{"ok":false,"error_code":403,"description":"{desc}"}}"#);
            assert!(!registry.observe_forbidden(TOKEN, Some("123"), &body, 0));
            assert!(!registry.is_blocked(TOKEN, 123));
        }

        registry.restore(TOKEN, -100123);
        assert!(!registry.is_blocked(TOKEN, -100123));
        assert!(registry
            .failure_for_bot_key(&TelegramRecipientBlockRegistry::bot_key(TOKEN), "-100123")
            .is_none());
    }
}
