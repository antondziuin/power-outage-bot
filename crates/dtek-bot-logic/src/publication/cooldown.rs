use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use dtek_core::models::TelegramApiResult;
use dtek_storage::telegram_cooldowns::ChatCooldownStore;
use parking_lot::RwLock;

use super::flow::read_retry_after;

const MISSING_CHAT_NOTICE_RETRY_SECS: i64 = 60;

/// Thread-safe per-chat Telegram cooldown tracker (`_telegramChatCooldownUntil`).
#[derive(Debug, Default)]
pub struct ChatCooldownTracker {
    cooldowns: RwLock<HashMap<String, DateTime<Utc>>>,
    store: Option<ChatCooldownStore>,
    missing_chat_notice_retry_at: RwLock<HashMap<String, DateTime<Utc>>>,
}

impl ChatCooldownTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restore before starting any publication tasks. The unrelated notice
    /// reservation for a missing chat remains local to the current attempt.
    pub(crate) async fn restore(store: Option<ChatCooldownStore>, now_utc: DateTime<Utc>) -> Self {
        let Some(store) = store else {
            return Self::new();
        };
        let active = store.load(now_utc).await.unwrap_or_else(|_| {
            tracing::warn!("Could not restore Telegram chat cooldowns");
            HashMap::new()
        });
        Self {
            cooldowns: RwLock::new(active),
            store: Some(store),
            ..Self::default()
        }
    }

    /// Returns `true` if `chat_id` is currently in a cooldown window.
    #[must_use]
    pub fn is_cooling_down(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool {
        self.cooldowns
            .read()
            .get(chat_id)
            .is_some_and(|&until| until > now_utc)
    }

    /// Returns the cooldown deadline if active.
    #[must_use]
    pub fn cooldown_until(&self, chat_id: &str, now_utc: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.cooldowns
            .read()
            .get(chat_id)
            .copied()
            .filter(|&until| until > now_utc)
    }

    /// Starts or extends a per-chat cooldown based on Telegram's `retry_after` or `fallback`.
    pub async fn start_cooldown(
        &self,
        chat_id: &str,
        result: &TelegramApiResult,
        now_utc: DateTime<Utc>,
        fallback: Option<Duration>,
    ) {
        let raw_delay = read_retry_after(result)
            .or(fallback)
            .unwrap_or_else(|| Duration::seconds(30));
        let delay = Duration::seconds(raw_delay.num_seconds().clamp(1, 3600));
        let until = now_utc + delay;
        {
            let mut map = self.cooldowns.write();
            if map.get(chat_id).is_some_and(|known| *known >= until) {
                return;
            }
            map.insert(chat_id.to_owned(), until);
        }
        // The pause applies immediately, including while the SQLite write is pending.
        if let Some(store) = &self.store {
            if store.extend(chat_id, until).await.is_err() {
                tracing::warn!("Could not persist Telegram chat cooldown");
            }
        }
    }

    /// Removes expired chat cooldown entries.
    pub fn prune(&self, now_utc: DateTime<Utc>) {
        self.cooldowns
            .write()
            .retain(|_, &mut until| until > now_utc);
        self.missing_chat_notice_retry_at
            .write()
            .retain(|_, &mut until| until > now_utc);
    }

    /// Checks and reserves a 1-minute retry window for missing-chat owner notifications.
    pub fn try_reserve_missing_chat_notice(
        &self,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> bool {
        let mut map = self.missing_chat_notice_retry_at.write();
        if map
            .get(subscription_id)
            .is_some_and(|&until| until > now_utc)
        {
            return false;
        }
        map.insert(
            subscription_id.to_string(),
            now_utc + Duration::seconds(MISSING_CHAT_NOTICE_RETRY_SECS),
        );
        true
    }

    /// Clears the retry guard after a missing-chat notice is delivered.
    pub fn clear_missing_chat_notice_retry(&self, subscription_id: &str) {
        self.missing_chat_notice_retry_at
            .write()
            .remove(subscription_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::SqliteOperationalStoresAdapter;
    use crate::ports::OperationalStoresPort;
    use crate::publication::RegionalWatchCoordinator;
    use std::sync::Arc;

    #[tokio::test]
    async fn restart_restores_only_active_chat_pauses_and_shares_them_with_regional_delivery(
    ) -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = temp.path().join("state.db");
        let ops = SqliteOperationalStoresAdapter::default();
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let until = now + Duration::seconds(90);
        let flood = TelegramApiResult::failed(Some(429), Some("retry after 90".into()), None, true);
        {
            let tracker = ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 1), now).await;
            tracker.start_cooldown("42", &flood, now, None).await;
            tracker
                .start_cooldown(
                    "43",
                    &TelegramApiResult::failed(Some(400), None, None, true),
                    now,
                    Some(Duration::seconds(30)),
                )
                .await;
        }
        let restarted_at = now + Duration::seconds(30);
        let tracker = Arc::new(
            ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 1), restarted_at).await,
        );
        assert_eq!(tracker.cooldowns.read().len(), 1);
        assert_eq!(tracker.cooldown_until("42", restarted_at), Some(until));
        assert!(!tracker.is_cooling_down("43", restarted_at));
        let regional = RegionalWatchCoordinator::with_cooldowns(Arc::clone(&tracker));
        assert_eq!(
            regional.try_get_regional_chat_delay("42", restarted_at),
            Some(until)
        );
        assert_eq!(regional.try_get_regional_chat_delay("42", until), None);
        regional
            .cooldowns()
            .start_cooldown("44", &flood, restarted_at, None)
            .await;
        assert!(tracker.is_cooling_down("44", restarted_at));
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_writes_keep_the_longest_pause_per_bot_and_chat() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = temp.path().join("state.db");
        let ops = SqliteOperationalStoresAdapter::default();
        assert!(ops.chat_cooldown_store(&db, 0).is_none());
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let first = ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 1), now).await;
        let second = ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 1), now).await;
        let other = ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 2), now).await;
        let result = TelegramApiResult::failed(Some(429), None, None, true);
        tokio::join!(
            first.start_cooldown("42", &result, now, Some(Duration::seconds(90))),
            second.start_cooldown("42", &result, now, Some(Duration::seconds(30))),
            other.start_cooldown("42", &result, now, Some(Duration::seconds(15))),
        );
        // A late, shorter update from a different worker must never undo the maximum.
        second
            .start_cooldown("42", &result, now, Some(Duration::seconds(45)))
            .await;
        let one = ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 1), now).await;
        let two = ChatCooldownTracker::restore(ops.chat_cooldown_store(&db, 2), now).await;
        assert_eq!(
            one.cooldown_until("42", now),
            Some(now + Duration::seconds(90))
        );
        assert_eq!(
            two.cooldown_until("42", now),
            Some(now + Duration::seconds(15))
        );
        Ok(())
    }

    #[tokio::test]
    async fn storage_failure_preserves_the_in_memory_pause() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let tracker =
            ChatCooldownTracker::restore(ChatCooldownStore::new(temp.path(), 1), now).await;
        let result = TelegramApiResult::failed(Some(429), None, None, true);
        tracker.start_cooldown("42", &result, now, None).await;
        assert_eq!(
            tracker.cooldown_until("42", now),
            Some(now + Duration::seconds(30))
        );
        Ok(())
    }
}
