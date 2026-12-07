use std::num::NonZeroUsize;

use lru::LruCache;
use parking_lot::Mutex;
use serde_json::Value;

use crate::http_util::sha256_upper_hex;
use crate::telegram::types::TelegramApiResult;

/// Maximum number of cached Telegram `file_id` references (matches C# `PhotoFileIdCacheCapacity`).
pub const PHOTO_FILE_ID_CACHE_CAPACITY: usize = 2048;

const INVALID_FILE_ID_MARKERS: &[&str] = &[
    "wrong file identifier",
    "invalid file_id",
    "file_reference_expired",
    "wrong remote file identifier",
    "file reference expired",
];

/// Bounded 2048-entry LRU cache mapping `UPPERCASE_SHA256(token):UPPERCASE_SHA256(png)`
/// to Telegram's highest-resolution `file_id`.
///
/// Faithfully ports `TelegramApiClient.PhotoCache.cs`.
pub struct PhotoFileIdCache {
    cache: Mutex<LruCache<String, String>>,
}

impl std::fmt::Debug for PhotoFileIdCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhotoFileIdCache")
            .field("len", &self.cache.lock().len())
            .finish()
    }
}

impl Default for PhotoFileIdCache {
    fn default() -> Self {
        Self::new(PHOTO_FILE_ID_CACHE_CAPACITY)
    }
}

impl PhotoFileIdCache {
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).unwrap_or(NonZeroUsize::MIN);
        Self {
            cache: Mutex::new(LruCache::new(cap)),
        }
    }

    /// Computes `UPPERCASE_SHA256(token):UPPERCASE_SHA256(png_bytes)`.
    pub fn cache_key(bot_token: &str, png_bytes: &[u8]) -> String {
        format!(
            "{}:{}",
            sha256_upper_hex(bot_token.as_bytes()),
            sha256_upper_hex(png_bytes)
        )
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.cache.lock().get(key).cloned()
    }

    pub fn put(&self, key: String, file_id: String) {
        self.cache.lock().put(key, file_id);
    }

    /// Parses Telegram's `sendPhoto` JSON response and caches the largest photo's `file_id`.
    /// Malformed or missing metadata is silently ignored so accepted sends are never undone.
    pub fn cache_from_response(&self, key: &str, response_body: Option<&str>) {
        let Some(body) = response_body else {
            return;
        };
        if body.trim().is_empty() {
            return;
        }
        let Ok(doc) = serde_json::from_str::<Value>(body) else {
            return;
        };
        let Some(photos) = doc
            .get("result")
            .and_then(|r| r.get("photo"))
            .and_then(Value::as_array)
        else {
            return;
        };

        let best = photos
            .iter()
            .filter_map(|photo| {
                let id = photo.get("file_id").and_then(Value::as_str)?;
                let area = photo_size_value(photo, "width")
                    .saturating_mul(photo_size_value(photo, "height"));
                let file_size = photo_size_value(photo, "file_size");
                Some((area, file_size, id))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        if let Some((_, _, file_id)) = best {
            if !file_id.trim().is_empty() {
                self.cache.lock().put(key.to_owned(), file_id.to_owned());
            }
        }
    }

    /// Evicts `key` only if the cached `file_id` still equals `expected_file_id`.
    pub fn remove_if_matches(&self, key: &str, expected_file_id: &str) {
        let mut guard = self.cache.lock();
        if guard.peek(key).is_some_and(|v| v == expected_file_id) {
            guard.pop(key);
        }
    }

    /// Returns `true` when Telegram explicitly rejected a cached `file_id` reference (HTTP 400).
    pub fn is_invalid_photo_file_id(result: &TelegramApiResult) -> bool {
        if !result.is_explicit_rejection || result.status_code != Some(400) {
            return false;
        }
        let Some(error_text) = result.error_text.as_deref() else {
            return false;
        };
        let lower = error_text.to_ascii_lowercase();
        INVALID_FILE_ID_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
    }
}

fn photo_size_value(photo: &Value, name: &str) -> i64 {
    photo
        .get(name)
        .and_then(Value::as_i64)
        .map_or(0, |n| n.clamp(0, i64::from(i32::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_largest_resolution_even_without_file_size() {
        let cache = PhotoFileIdCache::default();
        let key = PhotoFileIdCache::cache_key("bot", &[1, 2]);
        let body = r#"{"ok":true,"result":{"message_id":77,"photo":[{"file_id":"thumbnail","width":90,"height":90},{"file_id":"full-size","width":860,"height":1400}]}}"#;
        cache.cache_from_response(&key, Some(body));
        assert_eq!(cache.get(&key).as_deref(), Some("full-size"));
    }

    #[test]
    fn falls_back_to_largest_file_size_when_dimensions_missing() {
        let cache = PhotoFileIdCache::default();
        let key = PhotoFileIdCache::cache_key("bot", &[1, 2]);
        let body = r#"{"ok":true,"result":{"message_id":77,"photo":[{"file_id":"cached-small","file_size":100},{"file_id":"cached-large","file_size":1000}]}}"#;
        cache.cache_from_response(&key, Some(body));
        assert_eq!(cache.get(&key).as_deref(), Some("cached-large"));
    }

    #[test]
    fn conditional_eviction_and_lru_bound_work() {
        let cache = PhotoFileIdCache::new(2);
        let k1 = PhotoFileIdCache::cache_key("bot", &[1]);
        let k2 = PhotoFileIdCache::cache_key("bot", &[2]);
        let k3 = PhotoFileIdCache::cache_key("bot", &[3]);

        cache.put(k1.clone(), "f1".to_owned());
        cache.put(k2.clone(), "f2".to_owned());
        // Touch k1 so k2 is LRU.
        assert_eq!(cache.get(&k1).as_deref(), Some("f1"));
        cache.put(k3.clone(), "f3".to_owned());
        assert_eq!(cache.get(&k2), None);
        assert_eq!(cache.get(&k1).as_deref(), Some("f1"));

        // Mismatched expected id does not evict.
        cache.remove_if_matches(&k1, "wrong");
        assert_eq!(cache.get(&k1).as_deref(), Some("f1"));
        cache.remove_if_matches(&k1, "f1");
        assert_eq!(cache.get(&k1), None);
    }

    #[test]
    fn keys_isolate_by_bot_token_and_bytes() {
        let a = PhotoFileIdCache::cache_key("bot-1", &[1, 2]);
        let b = PhotoFileIdCache::cache_key("bot-2", &[1, 2]);
        let c = PhotoFileIdCache::cache_key("bot-1", &[1, 3]);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert!(a.contains(':'));
    }
}
