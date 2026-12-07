use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use rand::RngCore;
use regex::Regex;
use serde::Serialize;

use crate::clock::Clock;

pub const MAXIMUM_DRAFTS: usize = 128;
pub const MAXIMUM_DRAFTS_PER_OWNER: usize = 32;
pub const MAXIMUM_STORED_BYTES: usize = 16 * 1024 * 1024;
pub const DRAFT_LIFETIME_HOURS: i64 = 1;
const REUSE_MINIMUM_REMAINING_SECONDS: i64 = 15;

static FILE_NAME_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: static ASCII filename regex.
    match Regex::new(r"\A[a-zA-Z0-9][a-zA-Z0-9_-]{0,70}\.html\z") {
        Ok(re) => re,
        Err(_) => unreachable!("static FILE_NAME_REGEX failed to compile"),
    }
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateEditorSession {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    pub file_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateEditorDraft {
    pub html: String,
    pub scope: String,
    pub expires_at: DateTime<Utc>,
    pub file_name: String,
}

#[derive(Debug, Clone)]
struct DraftEntry {
    owner_id: i64,
    html: String,
    scope: String,
    expires_at: DateTime<Utc>,
    bytes: usize,
    file_name: String,
}

#[derive(Debug, Default)]
struct StoreInner {
    drafts: HashMap<String, DraftEntry>,
    stored_bytes: usize,
}

/// Read-only, expiring in-memory design handoffs (`TemplateEditorDraftStore.cs`).
/// Caps: 1h non-sliding TTL, 128 global / 32 per owner / 16 MiB total.
pub struct TemplateEditorDraftStore {
    clock: Arc<dyn Clock>,
    inner: Mutex<StoreInner>,
}

impl TemplateEditorDraftStore {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            inner: Mutex::new(StoreInner::default()),
        }
    }

    /// Creates or reuses an expiring draft handoff. Caller supplies `validate_html`
    /// (typically `ScheduleHtmlTemplateValidator::validate_and_normalize`).
    pub fn create_with_validator<F>(
        &self,
        owner_id: i64,
        html: &str,
        scope: &str,
        filename: Option<&str>,
        validate_html: F,
    ) -> Result<Option<TemplateEditorSession>, String>
    where
        F: FnOnce(&str) -> Result<String, String>,
    {
        if scope != "address" && scope != "region" {
            return Err("Некоректний тип графіка.".to_string());
        }
        let normalized = validate_html(html)?;
        let bytes = normalized.len();
        let file_name = normalize_file_name(filename);

        let mut guard = self.inner.lock();
        let now = self.clock.now_utc();
        prune(&mut guard, now);

        let reuse_cutoff = now + Duration::seconds(REUSE_MINIMUM_REMAINING_SECONDS);
        for (existing_token, entry) in &guard.drafts {
            if entry.owner_id == owner_id
                && entry.scope == scope
                && entry.file_name == file_name
                && entry.html == normalized
                && entry.expires_at > reuse_cutoff
            {
                return Ok(Some(TemplateEditorSession {
                    token: existing_token.clone(),
                    expires_at: entry.expires_at,
                    file_name: entry.file_name.clone(),
                }));
            }
        }

        let owner_count = guard
            .drafts
            .values()
            .filter(|e| e.owner_id == owner_id)
            .count();
        if guard.drafts.len() >= MAXIMUM_DRAFTS
            || guard.stored_bytes.saturating_add(bytes) > MAXIMUM_STORED_BYTES
            || owner_count >= MAXIMUM_DRAFTS_PER_OWNER
        {
            return Ok(None);
        }

        let mut token_bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut token_bytes);
        let token = URL_SAFE_NO_PAD.encode(token_bytes);
        let expires_at = now + Duration::hours(DRAFT_LIFETIME_HOURS);

        guard.drafts.insert(
            token.clone(),
            DraftEntry {
                owner_id,
                html: normalized,
                scope: scope.to_string(),
                expires_at,
                bytes,
                file_name: file_name.clone(),
            },
        );
        guard.stored_bytes = guard.stored_bytes.saturating_add(bytes);

        Ok(Some(TemplateEditorSession {
            token,
            expires_at,
            file_name,
        }))
    }

    pub fn read(&self, token: Option<&str>) -> Option<TemplateEditorDraft> {
        let token = token?;
        if !is_well_formed_draft_token(token) {
            return None;
        }
        let mut guard = self.inner.lock();
        let now = self.clock.now_utc();
        prune(&mut guard, now);
        guard.drafts.get(token).map(|entry| TemplateEditorDraft {
            html: entry.html.clone(),
            scope: entry.scope.clone(),
            expires_at: entry.expires_at,
            file_name: entry.file_name.clone(),
        })
    }
}

fn prune(inner: &mut StoreInner, now: DateTime<Utc>) {
    let expired_keys: Vec<String> = inner
        .drafts
        .iter()
        .filter(|(_, entry)| entry.expires_at <= now)
        .map(|(k, _)| k.clone())
        .collect();
    for key in expired_keys {
        if let Some(removed) = inner.drafts.remove(&key) {
            inner.stored_bytes = inner.stored_bytes.saturating_sub(removed.bytes);
        }
    }
}

pub fn is_well_formed_draft_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn normalize_file_name(filename: Option<&str>) -> String {
    match filename {
        Some(name) if name.len() <= 80 && FILE_NAME_REGEX.is_match(name) => name.to_string(),
        _ => "schedule-template.html".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::test_clock::FixedClock;
    use chrono::TimeZone;

    fn identity_validator(html: &str) -> Result<String, String> {
        Ok(html.trim().to_string())
    }

    #[test]
    fn enforces_per_owner_and_global_bounds_and_non_sliding_expiry() {
        let clock = Arc::new(FixedClock::new(
            Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap(),
        ));
        let store = TemplateEditorDraftStore::new(clock.clone());
        let base_html =
            "<!doctype html><html><head></head><body><main>{{schedule}}</main></body></html>";

        let first = store
            .create_with_validator(42, base_html, "address", None, identity_validator)
            .unwrap()
            .unwrap();
        for i in 1..MAXIMUM_DRAFTS_PER_OWNER {
            let variant = base_html.replace("<head>", &format!("<head><title>{i}</title>"));
            assert!(store
                .create_with_validator(42, &variant, "address", None, identity_validator)
                .unwrap()
                .is_some());
        }
        // 33rd for owner 42 rejected.
        assert!(store
            .create_with_validator(
                42,
                &base_html.replace("<head>", "<head><title>cap</title>"),
                "address",
                None,
                identity_validator
            )
            .unwrap()
            .is_none());

        // Fill remaining global slots with distinct owners.
        for i in MAXIMUM_DRAFTS_PER_OWNER..MAXIMUM_DRAFTS {
            assert!(store
                .create_with_validator(
                    1000 + i as i64,
                    base_html,
                    "region",
                    None,
                    identity_validator
                )
                .unwrap()
                .is_some());
        }
        // 129th globally rejected.
        assert!(store
            .create_with_validator(99999, base_html, "region", None, identity_validator)
            .unwrap()
            .is_none());

        clock.advance(Duration::minutes(59));
        assert!(store.read(Some(&first.token)).is_some());
        clock.advance(Duration::minutes(1));
        assert!(store.read(Some(&first.token)).is_none());
        assert!(store
            .create_with_validator(42, base_html, "address", None, identity_validator)
            .unwrap()
            .is_some());
    }

    #[test]
    fn reuses_identical_live_design_without_extending_expiry() {
        let clock = Arc::new(FixedClock::new(
            Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap(),
        ));
        let store = TemplateEditorDraftStore::new(clock.clone());
        let html =
            "<!doctype html><html><head></head><body><main>{{schedule}}</main></body></html>";

        let first = store
            .create_with_validator(
                42,
                html,
                "address",
                Some("selected.html"),
                identity_validator,
            )
            .unwrap()
            .unwrap();
        let reused = store
            .create_with_validator(
                42,
                &format!("\n {html}\n"),
                "address",
                Some("selected.html"),
                identity_validator,
            )
            .unwrap()
            .unwrap();
        assert_eq!(first, reused);

        clock.advance(Duration::minutes(59));
        let still_reused = store
            .create_with_validator(
                42,
                html,
                "address",
                Some("selected.html"),
                identity_validator,
            )
            .unwrap()
            .unwrap();
        assert_eq!(first, still_reused);

        // Within last 15s -> mints a new token rather than reusing expiring one.
        clock.advance(Duration::seconds(50));
        let renewed = store
            .create_with_validator(
                42,
                html,
                "address",
                Some("selected.html"),
                identity_validator,
            )
            .unwrap()
            .unwrap();
        assert_ne!(first.token, renewed.token);
        assert!(store.read(Some(&first.token)).is_some());
        clock.advance(Duration::seconds(10));
        assert!(store.read(Some(&first.token)).is_none());
        assert!(store.read(Some(&renewed.token)).is_some());
    }

    #[test]
    fn sanitizes_malicious_filenames() {
        assert_eq!(
            normalize_file_name(Some("my-design.html")),
            "my-design.html"
        );
        assert_eq!(
            normalize_file_name(Some("../../injected\r\n.html")),
            "schedule-template.html"
        );
        assert_eq!(normalize_file_name(None), "schedule-template.html");
    }
}
