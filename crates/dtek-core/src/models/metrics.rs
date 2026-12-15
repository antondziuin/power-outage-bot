use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Supplier schedule version identifier (`ScheduleDeliveryObservation`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScheduleDeliveryObservation {
    pub source_key: String,
    pub update_id: String,
}

/// Regional Data API snapshot identifier (`DataApiSnapshotObservation`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataApiSnapshotObservation {
    pub snapshot_id: i64,
    pub observed_at_utc: Option<DateTime<Utc>>,
}

/// Immutable publication identity observed for one subscription (`ScheduleDeliveryRecipientKey`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScheduleDeliveryRecipientKey {
    pub source_key: String,
    pub subscription_id: String,
    pub publication_key: String,
}

/// Confirmed exclusion tied to a specific supplier update and publication (`ScheduleDeliveryRecipientExclusion`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScheduleDeliveryRecipientExclusion {
    pub source_key: String,
    pub update_id: String,
    pub subscription_id: String,
    pub publication_key: String,
}

/// Delivery attempt progress for a single recipient (`ScheduleDeliveryRecipientProgress`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDeliveryRecipientProgress {
    pub attempts: i32,
    pub has_complete_attempt_history: bool,
    pub first_attempt_at_utc: Option<DateTime<Utc>>,
    pub last_attempt_at_utc: Option<DateTime<Utc>>,
    pub last_decision_at_utc: Option<DateTime<Utc>>,
    pub reason_code: String,
    pub last_error: Option<String>,
    pub retry_not_before_utc: Option<DateTime<Utc>>,
}

impl Default for ScheduleDeliveryRecipientProgress {
    fn default() -> Self {
        Self {
            attempts: 0,
            has_complete_attempt_history: true,
            first_attempt_at_utc: None,
            last_attempt_at_utc: None,
            last_decision_at_utc: None,
            reason_code: "queued".to_string(),
            last_error: None,
            retry_not_before_utc: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDeliveryRecipientSnapshot {
    pub subscription_id: String,
    pub status: String,
    /// Latest positive Telegram acknowledgement for this subscription in this pass.
    pub accepted_at_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub first_accepted_at_utc: Option<DateTime<Utc>>,
    pub progress: ScheduleDeliveryRecipientProgress,
    pub publication_key: Option<String>,
}

/// End-to-end delivery latency and completion metrics for one regional update (`ScheduleDeliveryMetric`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleDeliveryMetric {
    pub source_key: String,
    pub source_name: String,
    pub update_id: String,
    pub detected_at_utc: DateTime<Utc>,
    pub source_updated_at_utc: Option<DateTime<Utc>>,
    pub data_api_snapshot_id: Option<i64>,
    pub data_api_observed_at_utc: Option<DateTime<Utc>>,
    pub finished_at_utc: Option<DateTime<Utc>>,
    pub status: String,
    pub expected: i32,
    pub delivered: i32,
    pub unchanged: i32,
    pub failed: i32,
    pub superseded: i32,
    pub excluded: i32,
    pub first_delivery_milliseconds: Option<f64>,
    pub worst_delivery_milliseconds: Option<f64>,
    pub worst_queue_wait_milliseconds: Option<f64>,
    pub stage_milliseconds: BTreeMap<String, f64>,
}

impl ScheduleDeliveryMetric {
    /// Expected already excludes blocked recipients. Failed subscriptions still need attention.
    pub fn remaining(&self) -> i32 {
        (self.expected - self.delivered - self.unchanged - self.superseded).max(0)
    }

    pub fn is_complete(&self) -> bool {
        self.status == "completed" && self.remaining() == 0 && self.failed == 0
    }
}

/// Durable cursor for restarting only an interrupted regional delivery pass.
#[derive(Debug, Clone)]
pub struct DeliveryRecovery {
    pub fingerprint: String,
    pub metric: ScheduleDeliveryMetric,
    pub rows: Vec<ScheduleDeliveryRecipientSnapshot>,
}

#[derive(Debug, Default)]
pub struct DeliveryHistoryPage {
    pub rows: Vec<ScheduleDeliveryMetric>,
    pub total: usize,
}

#[derive(Debug, Default)]
pub struct DeliveryRecipientsPage {
    pub rows: Vec<ScheduleDeliveryRecipientSnapshot>,
    pub total: usize,
    pub saved: usize,
    pub percentiles: Option<(usize, f64, f64)>,
}

impl DeliveryRecipientsPage {
    pub fn paged(
        mut rows: Vec<ScheduleDeliveryRecipientSnapshot>,
        detected: DateTime<Utc>,
        all: bool,
        page: usize,
        size: usize,
    ) -> Self {
        let mut times: Vec<_> = rows
            .iter()
            .filter(|row| row.status == "delivered")
            .filter_map(|r| r.accepted_at_utc)
            .filter(|at| *at >= detected)
            .map(|at| (at - detected).num_milliseconds())
            .collect();
        times.sort_unstable();
        let percentiles = (!times.is_empty()).then(|| {
            let rank = |p: usize| times[(times.len() * p).div_ceil(100) - 1] as f64;
            (times.len(), rank(50), rank(95))
        });
        let saved = rows.len();
        if !all {
            rows.retain(|row| matches!(row.status.as_str(), "pending" | "failed" | "superseded"));
        }
        rows.sort_by_cached_key(|row| {
            let rank = match row.status.as_str() {
                "failed" => 0,
                "pending" => 1,
                _ => 2,
            };
            (
                rank,
                row.subscription_id.to_ascii_lowercase(),
                row.subscription_id.clone(),
            )
        });
        let total = rows.len();
        let offset = delivery_page_offset(total, page, size);
        Self {
            rows: rows.into_iter().skip(offset).take(size).collect(),
            total,
            saved,
            percentiles,
        }
    }
}

pub fn delivery_page_offset(total: usize, page: usize, size: usize) -> usize {
    let size = size.max(1);
    page.min(total.saturating_sub(1) / size) * size
}
