use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::bot_state::ChannelSubscriptionState;
use url::Url;

use crate::mykolaiv::MYKOLAIV_HOST;

/// One scheduled address/group sync batch emitted by `AddressSyncScheduler`.
#[derive(Debug, Clone)]
pub struct ScheduledAddressSyncBatch {
    pub key: String,
    pub subscriptions: Vec<ChannelSubscriptionState>,
    pub spacing: Duration,
}

/// Round-robin batch scheduler for address and group-only subscriptions.
///
/// Faithfully ports `AddressSyncScheduler.cs`:
/// - Groups enabled subscriptions by canonical JSON array key:
///   - Group-only / all-groups: `["<REGION>","groups"]`
///   - Address-based: `["<REGION>","address","<CITY>","<STREET>","<HOUSE>"]`
///     (empty city when region is in `regions_without_city`; empty house for DTEK regions where
///     all houses on a street share one response; normalized per-house key for Mykolaiv `off.energy.mk.ua`).
/// - Spreads batches evenly across `max(1, sync_interval_minutes) * 60 / group_count` seconds
///   with a floor of 1 second.
/// - Anchors `next_sync_utc` to actual `mark_started(..., now_utc)` so slow requests never
///   create a catch-up burst.
#[derive(Debug, Clone, Default)]
pub struct AddressSyncScheduler {
    last_started_key: Option<String>,
    next_sync_utc: Option<DateTime<Utc>>,
}

impl AddressSyncScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_sync_utc(&self) -> Option<DateTime<Utc>> {
        self.next_sync_utc
    }

    pub fn get_due_batch(
        &self,
        subscriptions: &[ChannelSubscriptionState],
        options: &TelegramChannelOutageBotOptions,
        now_utc: DateTime<Utc>,
    ) -> Option<ScheduledAddressSyncBatch> {
        if let Some(next_due) = self.next_sync_utc {
            if now_utc < next_due {
                return None;
            }
        }

        let mut grouped: BTreeMap<String, Vec<ChannelSubscriptionState>> = BTreeMap::new();
        for sub in subscriptions.iter().filter(|s| s.enabled) {
            let key = build_batch_key(sub, options);
            grouped.entry(key).or_default().push(sub.clone());
        }
        if grouped.is_empty() {
            return None;
        }

        let group_count = grouped.len();
        let next_key = match self.last_started_key.as_deref() {
            None => grouped.keys().next()?.clone(),
            Some(last) => grouped
                .keys()
                .find(|k| k.as_str() > last)
                .or_else(|| grouped.keys().next())?
                .clone(),
        };

        let subs = grouped.remove(&next_key)?;
        let interval_minutes = f64::from(options.sync_interval_minutes.max(1));
        let spacing_secs = (interval_minutes * 60.0 / (group_count as f64)).max(1.0);
        let spacing = Duration::from_secs_f64(spacing_secs);

        Some(ScheduledAddressSyncBatch {
            key: next_key,
            subscriptions: subs,
            spacing,
        })
    }

    pub fn mark_started(&mut self, batch: &ScheduledAddressSyncBatch, now_utc: DateTime<Utc>) {
        self.last_started_key = Some(batch.key.clone());
        let chrono_spacing = chrono::Duration::from_std(batch.spacing)
            .unwrap_or_else(|_| chrono::Duration::seconds(1));
        self.next_sync_utc = Some(now_utc + chrono_spacing);
    }
}

fn build_batch_key(
    subscription: &ChannelSubscriptionState,
    options: &TelegramChannelOutageBotOptions,
) -> String {
    let region = normalize_lookup_part(&subscription.region_id);
    if subscription.is_all_groups_subscription
        || subscription
            .manual_group_key
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty())
    {
        return serde_json::to_string(&[region.as_str(), "groups"])
            .unwrap_or_else(|_| format!("[\"{region}\",\"groups\"]"));
    }

    let trimmed_region = subscription.region_id.trim();
    let requires_city = !options
        .regions_without_city
        .iter()
        .any(|r| r.trim().eq_ignore_ascii_case(trimmed_region));
    let city = if requires_city {
        normalize_lookup_part(&subscription.city)
    } else {
        String::new()
    };

    // DTEK returns every house on a street together; Mykolaiv requests each house separately.
    let per_house = options
        .region_sources
        .get(trimmed_region)
        .or_else(|| {
            options
                .region_sources
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(trimmed_region))
                .map(|(_, v)| v)
        })
        .and_then(|url| Url::parse(url).ok())
        .and_then(|uri| {
            uri.host_str()
                .map(|host| host.eq_ignore_ascii_case(MYKOLAIV_HOST))
        })
        .unwrap_or(false);

    let house = if per_house {
        normalize_lookup_part(&subscription.house)
            .replace(' ', "")
            .replace('-', "/")
    } else {
        String::new()
    };
    let street = normalize_lookup_part(&subscription.street);

    serde_json::to_string(&[
        region.as_str(),
        "address",
        city.as_str(),
        street.as_str(),
        house.as_str(),
    ])
    .unwrap_or_else(|_| format!("[\"{region}\",\"address\",\"{city}\",\"{street}\",\"{house}\"]"))
}

fn normalize_lookup_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(
        id: &str,
        region_id: &str,
        city: &str,
        street: &str,
        house: &str,
    ) -> ChannelSubscriptionState {
        ChannelSubscriptionState {
            subscription_id: id.to_string(),
            region_id: region_id.to_string(),
            city: city.to_string(),
            street: street.to_string(),
            house: house.to_string(),
            enabled: true,
            ..ChannelSubscriptionState::default()
        }
    }

    #[test]
    fn groups_dtek_houses_on_same_street_and_splits_mykolaiv_houses() -> anyhow::Result<()> {
        let mut opts = TelegramChannelOutageBotOptions {
            sync_interval_minutes: 6,
            ..TelegramChannelOutageBotOptions::default()
        };
        opts.region_sources.insert(
            "kyiv".to_string(),
            "https://www.dtek-kem.com.ua/ua/shutdowns".to_string(),
        );
        opts.region_sources.insert(
            "mykolaiv_obl".to_string(),
            "https://off.energy.mk.ua/".to_string(),
        );

        let subs = vec![
            sub("1", "kyiv", "ignored city", "вул. Хрещатик", "1"),
            sub("2", "kyiv", "other city", "вул.   Хрещатик", "2"),
            sub("3", "mykolaiv_obl", "м. Миколаїв", "вул. Соборна", "10-А"),
            sub("4", "mykolaiv_obl", "м. Миколаїв", "вул. Соборна", "10 / а"),
            sub("5", "mykolaiv_obl", "м. Миколаїв", "вул. Соборна", "12"),
        ];

        let mut scheduler = AddressSyncScheduler::new();
        let t0 = DateTime::parse_from_rfc3339("2026-10-21T12:00:00Z")?.with_timezone(&Utc);

        // 3 distinct batches: kyiv street (subs 1,2), mykolaiv house 10/А (subs 3,4), mykolaiv house 12 (sub 5)
        // Spacing = 6 * 60 / 3 = 120s
        let b1 = scheduler
            .get_due_batch(&subs, &opts, t0)
            .ok_or_else(|| anyhow::anyhow!("expected batch 1"))?;
        assert_eq!(b1.subscriptions.len(), 2);
        assert_eq!(b1.spacing, Duration::from_secs(120));
        scheduler.mark_started(&b1, t0);

        // Not due before t0 + 120s (no catch-up burst)
        assert!(scheduler
            .get_due_batch(&subs, &opts, t0 + chrono::Duration::seconds(119))
            .is_none());

        let t1 = t0 + chrono::Duration::seconds(150);
        let b2 = scheduler
            .get_due_batch(&subs, &opts, t1)
            .ok_or_else(|| anyhow::anyhow!("expected batch 2"))?;
        assert_eq!(b2.subscriptions.len(), 2);
        scheduler.mark_started(&b2, t1);
        // Anchored to t1 (150s), so next due is t1 + 120s = 270s
        assert_eq!(
            scheduler.next_sync_utc(),
            Some(t1 + chrono::Duration::seconds(120))
        );

        let t2 = t1 + chrono::Duration::seconds(120);
        let b3 = scheduler
            .get_due_batch(&subs, &opts, t2)
            .ok_or_else(|| anyhow::anyhow!("expected batch 3"))?;
        assert_eq!(b3.subscriptions.len(), 1);
        scheduler.mark_started(&b3, t2);

        // Wraps back around to b1
        let t3 = t2 + chrono::Duration::seconds(120);
        let b4 = scheduler
            .get_due_batch(&subs, &opts, t3)
            .ok_or_else(|| anyhow::anyhow!("expected wrap-around batch"))?;
        assert_eq!(b4.key, b1.key);
        Ok(())
    }

    #[test]
    fn groups_manual_and_all_groups_subscriptions_and_ignores_disabled() -> anyhow::Result<()> {
        let opts = TelegramChannelOutageBotOptions {
            sync_interval_minutes: 0, // clamped to >= 1 minute
            ..TelegramChannelOutageBotOptions::default()
        };

        let mut manual = sub("m1", "kyiv", "", "", "");
        manual.manual_group_key = Some("GPV1.1".to_string());

        let mut all_groups = sub("a1", "kyiv", "", "", "");
        all_groups.is_all_groups_subscription = true;

        let mut disabled = sub("d1", "odesa", "м. Одеса", "Дерибасівська", "1");
        disabled.enabled = false;

        let subs = vec![manual, all_groups, disabled];
        let scheduler = AddressSyncScheduler::new();
        let now = Utc::now();

        let batch = scheduler
            .get_due_batch(&subs, &opts, now)
            .ok_or_else(|| anyhow::anyhow!("expected groups batch"))?;
        assert_eq!(batch.key, "[\"KYIV\",\"groups\"]");
        assert_eq!(batch.subscriptions.len(), 2);
        assert_eq!(batch.spacing, Duration::from_secs(60));
        Ok(())
    }
}
