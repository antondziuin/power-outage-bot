use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use regex::Regex;
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::warn;

use crate::clock::Clock;

pub const MAXIMUM_GROUPS: usize = 240;
const FRESH_MINUTES: i64 = 30;
const RETRY_AFTER_FAILURE_MINUTES: i64 = 2;
const DEFAULT_WAIT: Duration = Duration::from_secs(6);

static STRICT_GPV_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: static ASCII GPV pattern.
    match Regex::new(r"\AGPV\d{1,4}\.\d{1,4}\z") {
        Ok(re) => re,
        Err(_) => unreachable!("static STRICT_GPV_REGEX failed to compile"),
    }
});

pub type GroupFetchFuture = Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>;
pub type GroupFetcherFn = Arc<dyn Fn(String) -> GroupFetchFuture + Send + Sync>;

#[derive(Clone)]
struct CacheEntry {
    started_at: DateTime<Utc>,
    receiver: watch::Receiver<Option<Option<Vec<String>>>>,
}

impl CacheEntry {
    fn is_usable(&self, now: DateTime<Utc>) -> bool {
        let state = self.receiver.borrow().clone();
        match state {
            None => true, // Still loading in background.
            Some(ref result) => {
                if now < self.started_at {
                    return false;
                }
                let ttl = if result.is_none() {
                    chrono::Duration::minutes(RETRY_AFTER_FAILURE_MINUTES)
                } else {
                    chrono::Duration::minutes(FRESH_MINUTES)
                };
                now - self.started_at < ttl
            }
        }
    }
}

/// Caches the real outage group keys of each region for template previews (`RegionGroupCatalog.cs`).
/// Slow fetches continue in the background without blocking request teardown.
pub struct RegionGroupCatalog {
    fetcher: GroupFetcherFn,
    clock: Arc<dyn Clock>,
    wait: Duration,
    entries: Mutex<HashMap<String, CacheEntry>>,
}

impl RegionGroupCatalog {
    pub fn new(fetcher: GroupFetcherFn, clock: Arc<dyn Clock>) -> Self {
        Self::with_wait(fetcher, clock, DEFAULT_WAIT)
    }

    pub fn with_wait(fetcher: GroupFetcherFn, clock: Arc<dyn Clock>, wait: Duration) -> Self {
        Self {
            fetcher,
            clock,
            wait,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub async fn get(
        &self,
        region_id: Option<&str>,
        known_regions: &[String],
    ) -> Option<Vec<String>> {
        let trimmed = region_id?.trim();
        let wanted = if trimmed.eq_ignore_ascii_case("k") {
            "kyiv"
        } else {
            trimmed
        };
        let region = known_regions
            .iter()
            .find(|k| k.eq_ignore_ascii_case(wanted))?
            .clone();

        let key = region.to_ascii_lowercase();
        let now = self.clock.now_utc();

        let mut rx = {
            let mut guard = self.entries.lock();
            let usable = guard.get(&key).is_some_and(|e| e.is_usable(now));
            if usable {
                guard.get(&key).map(|e| e.receiver.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                let fetcher = Arc::clone(&self.fetcher);
                let region_for_task = region.clone();
                tokio::spawn(async move {
                    let loaded = load_groups(fetcher, region_for_task).await;
                    let _ = tx.send(Some(loaded));
                });
                guard.insert(
                    key,
                    CacheEntry {
                        started_at: now,
                        receiver: rx.clone(),
                    },
                );
                Some(rx)
            }
        }?;

        if let Some(done) = rx.borrow().clone() {
            return done;
        }

        let wait_outcome = timeout(self.wait, rx.wait_for(|v| v.is_some())).await;
        match wait_outcome {
            Ok(Ok(guard)) => guard.clone().flatten(),
            _ => None,
        }
    }
}

async fn load_groups(fetcher: GroupFetcherFn, region: String) -> Option<Vec<String>> {
    match fetcher(region.clone()).await {
        Ok(raw_keys) => {
            let mut seen = HashSet::new();
            let mut groups: Vec<String> = raw_keys
                .into_iter()
                .filter(|k| {
                    (STRICT_GPV_REGEX.is_match(k)
                        || (region == "chernivtsi" && dtek_core::regions::is_whole_queue(k)))
                        && seen.insert(k.clone())
                })
                .collect();
            groups.sort_by(|a, b| compare_gpv_keys(a, b));
            groups.truncate(MAXIMUM_GROUPS);
            if groups.is_empty() {
                None
            } else {
                Some(groups)
            }
        }
        Err(err) => {
            warn!(
                region_id = %region,
                error = %err,
                "Could not load outage groups for template previews"
            );
            None
        }
    }
}

fn compare_gpv_keys(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> (u32, u32) {
        let rest = s.strip_prefix("GPV").unwrap_or(s);
        let (maj, min) = rest.split_once('.').unwrap_or((rest, "0"));
        (
            maj.parse().unwrap_or(u32::MAX),
            min.parse().unwrap_or(u32::MAX),
        )
    };
    parse(a).cmp(&parse(b)).then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::test_clock::FixedClock;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn filters_orders_caches_and_handles_legacy_kyiv_and_timeouts() {
        let clock = Arc::new(FixedClock::new(
            Utc.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap(),
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);

        let fetcher: GroupFetcherFn = Arc::new(move |region| {
            let counter = Arc::clone(&calls_clone);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                if region == "odesa" {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
                Ok(vec![
                    "GPV10.1".into(),
                    "GPV1.2".into(),
                    "GPV1.1".into(),
                    "<script>".into(),
                ])
            })
        });

        let catalog = RegionGroupCatalog::with_wait(fetcher, clock, Duration::from_millis(100));
        let known = vec!["kyiv".to_string(), "odesa".to_string()];

        // Legacy "k" maps to "kyiv", filters out "<script>", sorts numerically.
        let groups = catalog.get(Some("k"), &known).await.unwrap();
        assert_eq!(groups, vec!["GPV1.1", "GPV1.2", "GPV10.1"]);
        // Cached on second request.
        let cached = catalog.get(Some("kyiv"), &known).await.unwrap();
        assert_eq!(cached, groups);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Slow region times out gracefully returning None.
        assert!(catalog.get(Some("odesa"), &known).await.is_none());
    }
}
