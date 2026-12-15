use chrono::{DateTime, Duration, TimeZone, Utc};
use dtek_core::models::{
    HouseOutageNotificationClaim, HouseOutageObservation, HouseOutageTargetReservation,
    HouseOutageTargetReservationResult,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::dotnet_compat::{push_dotnet_json_string, sha256_hex_lower};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};

/// Computes the exact C# `HouseOutageObservation.EventKey` (lowercase SHA-256 of .NET-escaped JSON array).
pub fn house_outage_event_key(obs: &HouseOutageObservation) -> String {
    if !obs.reported {
        return "none".to_owned();
    }
    let mut json = String::with_capacity(
        obs.kind.len()
            + obs.reason.len()
            + obs.sub_type.len()
            + obs.start_text.len()
            + obs.end_text.len()
            + 32,
    );
    json.push('[');
    for (idx, field) in [
        obs.kind.as_str(),
        obs.reason.as_str(),
        obs.sub_type.as_str(),
        obs.start_text.as_str(),
        obs.end_text.as_str(),
    ]
    .iter()
    .enumerate()
    {
        if idx > 0 {
            json.push(',');
        }
        push_dotnet_json_string(&mut json, field);
    }
    json.push(']');
    sha256_hex_lower(json.as_bytes())
}

/// Wire representation matching C# `System.Text.Json` PascalCase serialization of `HouseOutageObservation`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HouseOutageObservationWire {
    reported: bool,
    kind: String,
    reason: String,
    sub_type: String,
    start_text: String,
    end_text: String,
    #[serde(default, skip_deserializing)]
    event_key: String,
    #[serde(default, skip_deserializing)]
    is_emergency: bool,
}

impl From<&HouseOutageObservation> for HouseOutageObservationWire {
    fn from(obs: &HouseOutageObservation) -> Self {
        Self {
            reported: obs.reported,
            kind: obs.kind.clone(),
            reason: obs.reason.clone(),
            sub_type: obs.sub_type.clone(),
            start_text: obs.start_text.clone(),
            end_text: obs.end_text.clone(),
            event_key: house_outage_event_key(obs),
            is_emergency: obs.is_emergency(),
        }
    }
}

impl From<HouseOutageObservationWire> for HouseOutageObservation {
    fn from(w: HouseOutageObservationWire) -> Self {
        Self {
            reported: w.reported,
            kind: w.kind,
            reason: w.reason,
            sub_type: w.sub_type,
            start_text: w.start_text,
            end_text: w.end_text,
        }
    }
}

/// Options for `HouseOutageNotificationStore::observe_and_claim`.
#[derive(Debug, Clone)]
pub struct HouseOutageObserveRequest {
    pub publication_id: String,
    pub target: String,
    pub observation: Option<HouseOutageObservation>,
    pub enabled: bool,
    pub now: DateTime<Utc>,
    pub emergency_only: bool,
    pub notify_restoration_time_changes: bool,
}

/// Only a standalone emergency notice successfully sent by this bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeExpiry {
    pub bot_id: i64,
    pub chat_id: String,
    pub message_id: i32,
    pub due: DateTime<Utc>,
}

/// Latest supplier house-outage observation and separately acknowledged Telegram delivery (`state.db`).
#[derive(Debug, Clone)]
pub struct HouseOutageNotificationStore {
    gate: Arc<Mutex<()>>,
}

impl Default for HouseOutageNotificationStore {
    fn default() -> Self {
        Self::new()
    }
}

impl HouseOutageNotificationStore {
    pub const UNCERTAIN_DELIVERY_DELAY_MINUTES: i64 = 10;

    pub fn new() -> Self {
        Self {
            gate: Arc::new(Mutex::new(())),
        }
    }

    /// Return only identifiers. A subsequent live observation is required to claim
    /// a notification and rewrites obsolete events atomically.
    pub async fn due_targets(
        &self,
        database_path: &Path,
        now: DateTime<Utc>,
    ) -> StorageResult<Vec<(String, String)>> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let mut stmt = conn.prepare(
                "SELECT h.publication_id, h.target FROM house_outage_notifications h
                 JOIN subscriptions s ON s.subscription_id=h.publication_id
                 WHERE h.pending_json IS NOT NULL AND h.ready_at <= ?1 AND h.uncertain_until <= ?1
                   AND s.enabled=1 AND s.notify_on_outage_info_changes=1
                 ORDER BY MAX(h.ready_at, h.uncertain_until), h.publication_id",
            )?;
            let rows = stmt.query_map([now.timestamp_millis()], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    pub async fn observe_and_claim(
        &self,
        database_path: &Path,
        req: HouseOutageObserveRequest,
    ) -> StorageResult<Option<HouseOutageNotificationClaim>> {
        if req.enabled && req.observation.is_none() {
            return Ok(None);
        }
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let mut observed: Option<HouseOutageObservation> = None;
            let mut delivered: Option<HouseOutageObservation> = None;
            let mut pending: Option<HouseOutageObservation> = None;
            let mut ready_at: i64 = 0;
            let mut uncertain_until: i64 = 0;
            let mut claim_token: Option<String> = None;

            let existing = tx
                .query_row(
                    "SELECT target,observed_json,delivered_json,pending_json,ready_at,uncertain_until,pending_token
                     FROM house_outage_notifications WHERE publication_id = ?1;",
                    params![req.publication_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()?;

            if let Some((stored_target, obs_json, del_json, pen_json, r_at, u_until, tok)) = existing
            {
                if stored_target == req.target {
                    observed = deserialize_obs(obs_json.as_deref())?;
                    delivered = deserialize_obs(del_json.as_deref())?;
                    pending = deserialize_obs(pen_json.as_deref())?;
                    ready_at = r_at;
                    uncertain_until = u_until;
                    claim_token = tok;
                }
            }

            let previously_observed = observed.clone();
            if let Some(incoming) = req.observation.clone() {
                observed = Some(incoming);
            }

            if !req.enabled {
                delivered = None;
                pending = None;
            } else if let Some(obs) = req.observation {
                let obs_key = house_outage_event_key(&obs);
                let del_key = delivered.as_ref().map(house_outage_event_key);
                let prev_obs_key = previously_observed.as_ref().map(house_outage_event_key);
                let pen_key = pending.as_ref().map(house_outage_event_key);

                if (obs.reported && req.emergency_only && !obs.is_emergency())
                    || (!obs.reported
                        && req.emergency_only
                        && delivered
                            .as_ref()
                            .is_some_and(|d| d.reported && !d.is_emergency()))
                {
                    delivered = None;
                    pending = None;
                } else if del_key.as_deref() == Some(obs_key.as_str()) {
                    pending = None;
                } else if !obs.reported && !delivered.as_ref().is_some_and(|d| d.reported) {
                    delivered = Some(obs);
                    pending = None;
                } else if obs.is_only_restoration_time_change_from(delivered.as_ref())
                    && (!req.notify_restoration_time_changes
                        || (prev_obs_key.as_deref() == Some(obs_key.as_str())
                            && pending.is_none()))
                {
                    pending = None;
                } else if pen_key.as_deref() != Some(obs_key.as_str()) {
                    pending = Some(obs);
                    ready_at = 0;
                    uncertain_until = 0;
                    claim_token = None;
                }
            }

            let now_ms = req.now.timestamp_millis();
            let mut claim: Option<HouseOutageNotificationClaim> = None;
            if let Some(pending_obs) = &pending {
                if ready_at <= now_ms && uncertain_until <= now_ms {
                    let token = Uuid::new_v4().simple().to_string();
                    uncertain_until = (req.now
                        + Duration::minutes(Self::UNCERTAIN_DELIVERY_DELAY_MINUTES))
                    .timestamp_millis();
                    claim = Some(HouseOutageNotificationClaim {
                        publication_id: req.publication_id.clone(),
                        target_fingerprint: req.target.clone(),
                        token: token.clone(),
                        observation: pending_obs.clone(),
                        previously_delivered: delivered.clone(),
                    });
                    claim_token = Some(token);
                }
            } else {
                ready_at = 0;
                uncertain_until = 0;
                claim_token = None;
            }

            tx.execute(
                "INSERT INTO house_outage_notifications(
                     publication_id,target,observed_json,delivered_json,pending_json,ready_at,uncertain_until,pending_token
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(publication_id) DO UPDATE SET
                     target = excluded.target,
                     observed_json = excluded.observed_json,
                     delivered_json = excluded.delivered_json,
                     pending_json = excluded.pending_json,
                     ready_at = excluded.ready_at,
                     uncertain_until = excluded.uncertain_until,
                     pending_token = excluded.pending_token;",
                params![
                    req.publication_id,
                    req.target,
                    serialize_obs(observed.as_ref())?,
                    serialize_obs(delivered.as_ref())?,
                    serialize_obs(pending.as_ref())?,
                    ready_at,
                    uncertain_until,
                    claim_token,
                ],
            )?;
            tx.commit()?;
            Ok(claim)
        })
        .await
    }

    /// Records that this publication actually sent its claimed report to the chat.
    pub async fn acknowledge(
        &self,
        database_path: &Path,
        claim: HouseOutageNotificationClaim,
    ) -> StorageResult<bool> {
        self.acknowledge_with_expiry(database_path, claim, None)
            .await
    }

    pub async fn acknowledge_with_expiry(
        &self,
        database_path: &Path,
        claim: HouseOutageNotificationClaim,
        expiry: Option<NoticeExpiry>,
    ) -> StorageResult<bool> {
        self.finish(database_path, claim, true, None, true, expiry)
            .await
    }

    /// One consumer per worker. A crash before settlement retries the same
    /// message ID, for which Telegram's not-found response is terminal.
    pub async fn due_expiries(
        &self,
        database_path: &Path,
        bot_id: i64,
        now: DateTime<Utc>,
    ) -> StorageResult<Vec<NoticeExpiry>> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let mut stmt = conn.prepare(
                "SELECT chat_id, message_id, due FROM emergency_notice_expiries
                 WHERE bot_id=?1 AND retry_at<=?2 ORDER BY retry_at LIMIT 32",
            )?;
            let jobs = stmt
                .query_map(params![bot_id, now.timestamp_millis()], |row| {
                    Ok(NoticeExpiry {
                        bot_id,
                        chat_id: row.get(0)?,
                        message_id: row.get(1)?,
                        due: DateTime::from_timestamp_millis(row.get(2)?)
                            .unwrap_or(DateTime::UNIX_EPOCH),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(jobs)
        })
        .await
    }

    pub async fn settle_expiry(
        &self,
        database_path: &Path,
        job: NoticeExpiry,
        retry: Option<DateTime<Utc>>,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            if let Some(at) = retry {
                conn.execute("UPDATE emergency_notice_expiries SET retry_at=?4 WHERE bot_id=?1 AND chat_id=?2 AND message_id=?3",
                    params![job.bot_id,job.chat_id,job.message_id,at.timestamp_millis()])?;
            } else {
                conn.execute("DELETE FROM emergency_notice_expiries WHERE bot_id=?1 AND chat_id=?2 AND message_id=?3",
                    params![job.bot_id,job.chat_id,job.message_id])?;
            }
            Ok(())
        }).await
    }

    /// Records that the same chat/topic already received this report from a sibling power line.
    pub async fn acknowledge_sibling_delivery(
        &self,
        database_path: &Path,
        claim: HouseOutageNotificationClaim,
    ) -> StorageResult<bool> {
        self.finish(database_path, claim, true, None, false, None)
            .await
    }

    pub async fn retry(
        &self,
        database_path: &Path,
        claim: HouseOutageNotificationClaim,
        retry_at: DateTime<Utc>,
    ) -> StorageResult<bool> {
        self.finish(database_path, claim, false, Some(retry_at), false, None)
            .await
    }

    /// Reserves a shared chat/topic target so sibling power lines of the same house never send duplicate notices.
    pub async fn reserve_target(
        &self,
        database_path: &Path,
        claim: HouseOutageNotificationClaim,
        now: DateTime<Utc>,
    ) -> StorageResult<HouseOutageTargetReservationResult> {
        let key = target_message_key(&claim);
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .query_row(
                    "SELECT sent_key,sent_by,reserved_key,reserved_by,reserved_until
                     FROM house_outage_target_notices WHERE target = ?1;",
                    params![claim.target_fingerprint],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;

            let (sent_key, sent_by, reserved_key, reserved_by, reserved_until) =
                existing.unwrap_or((None, None, None, None, 0));

            if sent_key.as_deref() == Some(key.as_str())
                && sent_by
                    .as_deref()
                    .is_some_and(|by| by != claim.publication_id)
            {
                return Ok(HouseOutageTargetReservationResult {
                    status: HouseOutageTargetReservation::AlreadySent,
                    retry_at: now,
                });
            }

            if sent_key.is_none()
                && claim.observation.reported
                && sibling_delivered(&tx, &claim, &key)?
            {
                return Ok(HouseOutageTargetReservationResult {
                    status: HouseOutageTargetReservation::AlreadySent,
                    retry_at: now,
                });
            }

            let now_ms = now.timestamp_millis();
            if reserved_key.as_deref() == Some(key.as_str())
                && reserved_by
                    .as_deref()
                    .is_some_and(|by| by != claim.publication_id)
                && reserved_until > now_ms
            {
                let retry_at = Utc
                    .timestamp_millis_opt(reserved_until)
                    .single()
                    .unwrap_or(now);
                return Ok(HouseOutageTargetReservationResult {
                    status: HouseOutageTargetReservation::InFlight,
                    retry_at,
                });
            }

            let until_ms = (now + Duration::minutes(Self::UNCERTAIN_DELIVERY_DELAY_MINUTES))
                .timestamp_millis();
            tx.execute(
                "INSERT INTO house_outage_target_notices(target,sent_key,sent_by,reserved_key,reserved_by,reserved_until)
                 SELECT ?1,NULL,NULL,?2,?3,?4
                 WHERE EXISTS(SELECT 1 FROM subscriptions WHERE subscription_id = ?3)
                 ON CONFLICT(target) DO UPDATE SET
                     reserved_key = excluded.reserved_key,
                     reserved_by = excluded.reserved_by,
                     reserved_until = excluded.reserved_until;",
                params![claim.target_fingerprint, key, claim.publication_id, until_ms],
            )?;
            tx.commit()?;
            Ok(HouseOutageTargetReservationResult {
                status: HouseOutageTargetReservation::Reserved,
                retry_at: now,
            })
        })
        .await
    }

    async fn finish(
        &self,
        database_path: &Path,
        claim: HouseOutageNotificationClaim,
        delivered: bool,
        retry_at: Option<DateTime<Utc>>,
        sent_to_chat: bool,
        expiry: Option<NoticeExpiry>,
    ) -> StorageResult<bool> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let finished = if delivered {
                tx.execute(
                    "UPDATE house_outage_notifications
                     SET delivered_json = pending_json, pending_json = NULL, ready_at = 0,
                         uncertain_until = 0, pending_token = NULL
                     WHERE publication_id = ?1 AND target = ?2 AND pending_token = ?3;",
                    params![claim.publication_id, claim.target_fingerprint, claim.token],
                )? == 1
            } else {
                let ready_ms = retry_at
                    .ok_or_else(|| {
                        StorageError::InvalidArgument("retry_at is required for retry.".to_owned())
                    })?
                    .timestamp_millis();
                tx.execute(
                    "UPDATE house_outage_notifications
                     SET ready_at = ?1, uncertain_until = 0, pending_token = NULL
                     WHERE publication_id = ?2 AND target = ?3 AND pending_token = ?4;",
                    params![
                        ready_ms,
                        claim.publication_id,
                        claim.target_fingerprint,
                        claim.token
                    ],
                )? == 1
            };

            let key = target_message_key(&claim);
            if let Some(job) = expiry {
                tx.execute(
                    "INSERT OR IGNORE INTO emergency_notice_expiries(bot_id, chat_id, message_id, due, retry_at)
                     VALUES (?1,?2,?3,?4,?4)",
                    params![job.bot_id,job.chat_id,job.message_id,job.due.timestamp_millis()],
                )?;
            }
            if sent_to_chat {
                tx.execute(
                    "INSERT INTO house_outage_target_notices(target,sent_key,sent_by,reserved_key,reserved_by,reserved_until)
                     SELECT ?1,?2,?3,NULL,NULL,0
                     WHERE EXISTS(SELECT 1 FROM subscriptions WHERE subscription_id = ?3)
                     ON CONFLICT(target) DO UPDATE SET
                         sent_key = excluded.sent_key,
                         sent_by = excluded.sent_by,
                         reserved_key = CASE WHEN reserved_by = ?3 AND reserved_key = ?2 THEN NULL ELSE reserved_key END,
                         reserved_by = CASE WHEN reserved_by = ?3 AND reserved_key = ?2 THEN NULL ELSE reserved_by END,
                         reserved_until = CASE WHEN reserved_by = ?3 AND reserved_key = ?2 THEN 0 ELSE reserved_until END;",
                    params![claim.target_fingerprint, key, claim.publication_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE house_outage_target_notices
                     SET reserved_key = NULL, reserved_by = NULL, reserved_until = 0
                     WHERE target = ?1 AND reserved_by = ?2 AND reserved_key = ?3;",
                    params![claim.target_fingerprint, claim.publication_id, key],
                )?;
            }
            tx.commit()?;
            Ok(finished)
        })
        .await
    }
}

fn target_message_key(claim: &HouseOutageNotificationClaim) -> String {
    if claim.observation.reported {
        house_outage_event_key(&claim.observation)
    } else {
        "none".to_owned()
    }
}

fn sibling_delivered(
    tx: &Transaction<'_>,
    claim: &HouseOutageNotificationClaim,
    key: &str,
) -> StorageResult<bool> {
    let mut stmt = tx.prepare(
        "SELECT delivered_json FROM house_outage_notifications
         WHERE target = ?1 AND publication_id <> ?2 AND delivered_json IS NOT NULL;",
    )?;
    let mut rows = stmt.query(params![claim.target_fingerprint, claim.publication_id])?;
    while let Some(row) = rows.next()? {
        let json: Option<String> = row.get(0)?;
        if let Some(obs) = deserialize_obs(json.as_deref())? {
            if obs.reported && house_outage_event_key(&obs) == key {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn serialize_obs(obs: Option<&HouseOutageObservation>) -> StorageResult<Option<String>> {
    match obs {
        None => Ok(None),
        Some(v) => Ok(Some(serde_json::to_string(
            &HouseOutageObservationWire::from(v),
        )?)),
    }
}

fn deserialize_obs(json: Option<&str>) -> StorageResult<Option<HouseOutageObservation>> {
    let Some(raw) = json else {
        return Ok(None);
    };
    let wire: HouseOutageObservationWire = serde_json::from_str(raw)?;
    Ok(Some(HouseOutageObservation::from(wire)))
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    let conn = open_rw_create(path, 10_000, true)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS house_outage_notifications(
            publication_id TEXT PRIMARY KEY REFERENCES subscriptions(subscription_id) ON DELETE CASCADE,
            target TEXT NOT NULL,
            observed_json TEXT,
            delivered_json TEXT,
            pending_json TEXT,
            ready_at INTEGER NOT NULL,
            uncertain_until INTEGER NOT NULL,
            pending_token TEXT
        );
        CREATE TABLE IF NOT EXISTS emergency_notice_expiries(
            bot_id INTEGER NOT NULL,
            chat_id TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            due INTEGER NOT NULL,
            retry_at INTEGER NOT NULL,
            PRIMARY KEY(bot_id, chat_id, message_id)
        );
        CREATE INDEX IF NOT EXISTS idx_emergency_notice_due ON emergency_notice_expiries(bot_id, retry_at);
        CREATE TABLE IF NOT EXISTS house_outage_target_notices(
            target TEXT PRIMARY KEY,
            sent_key TEXT,
            sent_by TEXT REFERENCES subscriptions(subscription_id) ON DELETE SET NULL,
            reserved_key TEXT,
            reserved_by TEXT REFERENCES subscriptions(subscription_id) ON DELETE SET NULL,
            reserved_until INTEGER NOT NULL DEFAULT 0
        );",
    )?;
    Ok(conn)
}
