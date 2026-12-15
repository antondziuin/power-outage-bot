use chrono::{DateTime, Duration, Utc};
use dtek_core::models::{ScheduleReminderClaim, ScheduleReminderOccurrence};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};

/// Maximum lateness accepted for a scheduled outage reminder (matches `ScheduleReminderPlanner.MaximumLateness`).
pub const SCHEDULE_REMINDER_MAXIMUM_LATENESS_SECONDS: i64 = 90;
// Before the worker starts Telegram transport, an abandoned reservation can
// safely be reclaimed within the next normal reminder tick.
const PRE_SEND_LEASE_SECONDS: i64 = 20;

/// Wire DTO matching C# `System.Text.Json` PascalCase serialization of `ScheduleReminderOccurrence`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ScheduleReminderOccurrenceWire {
    group: String,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    minutes: i32,
    #[serde(default, skip_deserializing)]
    event_key: String,
    #[serde(default, skip_deserializing)]
    due_at_utc: DateTime<Utc>,
}

impl From<&ScheduleReminderOccurrence> for ScheduleReminderOccurrenceWire {
    fn from(o: &ScheduleReminderOccurrence) -> Self {
        Self {
            group: o.group.clone(),
            start_utc: o.start_utc,
            end_utc: o.end_utc,
            minutes: o.minutes,
            event_key: o.event_key(),
            due_at_utc: o.due_at_utc(),
        }
    }
}

impl From<ScheduleReminderOccurrenceWire> for ScheduleReminderOccurrence {
    fn from(w: ScheduleReminderOccurrenceWire) -> Self {
        Self {
            group: w.group,
            start_utc: w.start_utc,
            end_utc: w.end_utc,
            minutes: w.minutes,
        }
    }
}

/// Short-lived reminder intents and durable acknowledgements in `state.db` (`schedule_reminders`).
#[derive(Debug, Clone)]
pub struct ScheduleReminderStore {
    gate: Arc<Mutex<()>>,
}

impl Default for ScheduleReminderStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleReminderStore {
    pub fn new() -> Self {
        Self {
            gate: Arc::new(Mutex::new(())),
        }
    }

    pub async fn observe_and_claim(
        &self,
        database_path: &Path,
        publication_id: &str,
        target: &str,
        occurrences: Vec<ScheduleReminderOccurrence>,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<ScheduleReminderClaim>> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        let pub_id = publication_id.to_owned();
        let target_owned = target.to_owned();
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let cutoff_ms = (now - Duration::days(7)).timestamp_millis();
            tx.execute(
                "UPDATE schedule_reminders SET active = 0 WHERE publication_id = ?1;",
                params![pub_id],
            )?;
            tx.execute(
                "DELETE FROM schedule_reminders WHERE start_at < ?1;",
                params![cutoff_ms],
            )?;

            for occ in &occurrences {
                let event_key = occ.event_key();
                let json = serde_json::to_string(&ScheduleReminderOccurrenceWire::from(occ))?;
                let start_ms = occ.start_utc.timestamp_millis();
                let due_ms = occ.due_at_utc().timestamp_millis();
                tx.execute(
                    "INSERT INTO schedule_reminders(
                         publication_id,event_key,target,occurrence_json,start_at,due_at,
                         active,delivered,ready_at,uncertain_until,pending_token
                     ) VALUES(?1,?2,?3,?4,?5,?6,1,0,0,0,NULL)
                     ON CONFLICT(publication_id,event_key) DO UPDATE SET
                         target = excluded.target,
                         occurrence_json = excluded.occurrence_json,
                         start_at = excluded.start_at,
                         due_at = excluded.due_at,
                         active = 1,
                         delivered = CASE WHEN schedule_reminders.target = excluded.target THEN schedule_reminders.delivered ELSE 0 END,
                         ready_at = CASE WHEN schedule_reminders.target = excluded.target THEN schedule_reminders.ready_at ELSE 0 END,
                         uncertain_until = CASE WHEN schedule_reminders.target = excluded.target THEN schedule_reminders.uncertain_until ELSE 0 END,
                         pending_token = CASE WHEN schedule_reminders.target = excluded.target THEN schedule_reminders.pending_token ELSE NULL END;",
                    params![pub_id, event_key, target_owned, json, start_ms, due_ms],
                )?;
            }

            let now_ms = now.timestamp_millis();
            let oldest_ms = (now
                - Duration::seconds(SCHEDULE_REMINDER_MAXIMUM_LATENESS_SECONDS))
            .timestamp_millis();
            let pending_json: Option<String> = tx
                .query_row(
                    "SELECT occurrence_json FROM schedule_reminders
                     WHERE publication_id = ?1 AND target = ?2 AND active = 1 AND delivered = 0
                       AND due_at <= ?3 AND due_at >= ?4 AND start_at > ?3
                       AND ready_at <= ?3 AND uncertain_until <= ?3
                     ORDER BY due_at LIMIT 1;",
                    params![pub_id, target_owned, now_ms, oldest_ms],
                    |r| r.get(0),
                )
                .optional()?;

            let claim = if let Some(json) = pending_json {
                let wire: ScheduleReminderOccurrenceWire = serde_json::from_str(&json)?;
                let occ = ScheduleReminderOccurrence::from(wire);
                let claim_token = Uuid::new_v4().simple().to_string();
                let guard_ms = (now + Duration::seconds(PRE_SEND_LEASE_SECONDS)).timestamp_millis();
                tx.execute(
                    "UPDATE schedule_reminders SET pending_token = ?1, uncertain_until = ?2
                     WHERE publication_id = ?3 AND event_key = ?4 AND target = ?5;",
                    params![claim_token, guard_ms, pub_id, occ.event_key(), target_owned],
                )?;
                Some(ScheduleReminderClaim {
                    publication_id: pub_id,
                    target_fingerprint: target_owned,
                    token: claim_token,
                    occurrence: occ,
                })
            } else {
                None
            };

            tx.commit()?;
            Ok(claim)
        })
        .await
    }

    /// Fence this specific claim immediately before handing off to Telegram.
    /// A second worker may have reclaimed an abandoned preflight, so checking
    /// the token, active schedule, lease and deadline in one UPDATE is essential.
    pub async fn mark_sending(
        &self,
        database_path: &Path,
        claim: ScheduleReminderClaim,
        now: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let updated = conn.execute(
                "UPDATE schedule_reminders SET uncertain_until = ?1
                 WHERE publication_id = ?2 AND event_key = ?3 AND target = ?4
                   AND pending_token = ?5 AND active = 1 AND delivered = 0
                   AND uncertain_until > ?6 AND uncertain_until <= ?7
                   AND due_at BETWEEN ?8 AND ?6 AND start_at > ?6",
                params![
                    (now + Duration::minutes(10)).timestamp_millis(),
                    claim.publication_id,
                    claim.occurrence.event_key(),
                    claim.target_fingerprint,
                    claim.token,
                    now.timestamp_millis(),
                    (now + Duration::seconds(PRE_SEND_LEASE_SECONDS)).timestamp_millis(),
                    (now - Duration::seconds(SCHEDULE_REMINDER_MAXIMUM_LATENESS_SECONDS))
                        .timestamp_millis(),
                ],
            )?;
            Ok(updated == 1)
        })
        .await
    }

    pub async fn acknowledge(
        &self,
        database_path: &Path,
        claim: ScheduleReminderClaim,
    ) -> StorageResult<bool> {
        self.finish(database_path, claim, true, None).await
    }

    pub async fn retry(
        &self,
        database_path: &Path,
        claim: ScheduleReminderClaim,
        when: DateTime<Utc>,
    ) -> StorageResult<bool> {
        self.finish(database_path, claim, false, Some(when)).await
    }

    async fn finish(
        &self,
        database_path: &Path,
        claim: ScheduleReminderClaim,
        delivered: bool,
        retry: Option<DateTime<Utc>>,
    ) -> StorageResult<bool> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let updated = if delivered {
                conn.execute(
                    "UPDATE schedule_reminders
                     SET delivered = 1, uncertain_until = 0, pending_token = NULL
                     WHERE publication_id = ?1 AND event_key = ?2 AND target = ?3 AND pending_token = ?4;",
                    params![
                        claim.publication_id,
                        claim.occurrence.event_key(),
                        claim.target_fingerprint,
                        claim.token
                    ],
                )?
            } else {
                let ready_ms = retry
                    .ok_or_else(|| {
                        StorageError::InvalidArgument("retry timestamp is required.".to_owned())
                    })?
                    .timestamp_millis();
                conn.execute(
                    "UPDATE schedule_reminders
                     SET ready_at = ?1, uncertain_until = 0, pending_token = NULL
                     WHERE publication_id = ?2 AND event_key = ?3 AND target = ?4 AND pending_token = ?5;",
                    params![
                        ready_ms,
                        claim.publication_id,
                        claim.occurrence.event_key(),
                        claim.target_fingerprint,
                        claim.token
                    ],
                )?
            };
            Ok(updated == 1)
        })
        .await
    }
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    let conn = open_rw_create(path, 10_000, true)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schedule_reminders(
            publication_id TEXT NOT NULL REFERENCES subscriptions(subscription_id) ON DELETE CASCADE,
            event_key TEXT NOT NULL,
            target TEXT NOT NULL,
            occurrence_json TEXT NOT NULL,
            start_at INTEGER NOT NULL,
            due_at INTEGER NOT NULL,
            active INTEGER NOT NULL,
            delivered INTEGER NOT NULL,
            ready_at INTEGER NOT NULL,
            uncertain_until INTEGER NOT NULL,
            pending_token TEXT,
            PRIMARY KEY(publication_id, event_key)
        );
        CREATE INDEX IF NOT EXISTS ix_schedule_reminders_start_at
            ON schedule_reminders(start_at);",
    )?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reminder_recovers_preflight_crash_but_never_replays_uncertain_send(
    ) -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("reminders.db");
        open_rw_create(&path, 1_000, true)?.execute_batch(
            "CREATE TABLE subscriptions(subscription_id TEXT PRIMARY KEY);
             INSERT INTO subscriptions VALUES ('s');",
        )?;
        let now = DateTime::<Utc>::UNIX_EPOCH + Duration::days(10);
        let events = vec![ScheduleReminderOccurrence {
            group: "GPV1.1".into(),
            start_utc: now + Duration::minutes(15),
            end_utc: now + Duration::minutes(75),
            minutes: 15,
        }];
        let old = ScheduleReminderStore::new()
            .observe_and_claim(&path, "s", "target", events.clone(), now)
            .await?
            .ok_or_else(|| StorageError::InvalidState("initial claim".into()))?;
        let store = ScheduleReminderStore::new();
        let resumed = now + Duration::seconds(30);
        let retry = store
            .observe_and_claim(&path, "s", "target", events.clone(), resumed)
            .await?
            .ok_or_else(|| StorageError::InvalidState("expected lease recovery".into()))?;
        assert!(!store.mark_sending(&path, old, resumed).await?);
        assert!(store.mark_sending(&path, retry.clone(), resumed).await?);
        assert!(!store.mark_sending(&path, retry, resumed).await?);
        assert!(ScheduleReminderStore::new()
            .observe_and_claim(&path, "s", "target", events, now + Duration::seconds(70))
            .await?
            .is_none());
        Ok(())
    }
}
