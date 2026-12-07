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
    pub accepted_at_utc: Option<DateTime<Utc>>,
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
    pub fn remaining(&self) -> i32 {
        (self.expected - self.delivered - self.unchanged - self.superseded).max(0)
    }

    pub fn is_complete(&self) -> bool {
        self.status == "completed"
    }
}
