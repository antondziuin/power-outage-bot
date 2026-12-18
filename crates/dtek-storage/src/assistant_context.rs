use chrono::{DateTime, Duration, NaiveDate, Utc};
use dtek_core::models::{AssistantAddressCandidate, AssistantGroupCandidate};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::error::StorageResult;
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};

pub const ASSISTANT_CONTEXT_DB_FILE_NAME: &str = "assistant-conversation-context.db";
const MAX_CONTEXT_JSON_LEN: usize = 12_000;

/// Structured selections persisted across restarts for the PowerMCP assistant.
/// Never stores tool results, message prose, or permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantStoredContext {
    pub scope: String,
    pub updated_at: DateTime<Utc>,
    pub address: Option<AssistantAddressCandidate>,
    pub owned_subscription_id: Option<i64>,
    pub group: Option<AssistantGroupCandidate>,
    pub source_id: Option<String>,
    pub source_label: Option<String>,
    pub requested_date: Option<NaiveDate>,
    pub schedule_intent: bool,
    pub power_status_intent: bool,
    pub power_focus: Option<String>,
    pub pending_group: Option<String>,
    pub pending_address_query: Option<String>,
}

/// Wire DTO matching C# `System.Text.Json` default PascalCase serialization.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AssistantAddressWire {
    source_id: String,
    settlement: String,
    street: String,
    building: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AssistantGroupWire {
    source_id: String,
    group: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AssistantStoredContextWire {
    scope: String,
    updated_at: DateTime<Utc>,
    address: Option<AssistantAddressWire>,
    owned_subscription_id: Option<i64>,
    group: Option<AssistantGroupWire>,
    source_id: Option<String>,
    source_label: Option<String>,
    requested_date: Option<NaiveDate>,
    schedule_intent: bool,
    power_status_intent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    power_focus: Option<String>,
    pending_group: Option<String>,
    #[serde(default)]
    pending_address_query: Option<String>,
}

impl From<&AssistantStoredContext> for AssistantStoredContextWire {
    fn from(v: &AssistantStoredContext) -> Self {
        Self {
            scope: v.scope.clone(),
            updated_at: v.updated_at,
            address: v.address.as_ref().map(|a| AssistantAddressWire {
                source_id: a.source_id.clone(),
                settlement: a.settlement.clone(),
                street: a.street.clone(),
                building: a.building.clone(),
            }),
            owned_subscription_id: v.owned_subscription_id,
            group: v.group.as_ref().map(|g| AssistantGroupWire {
                source_id: g.source_id.clone(),
                group: g.group.clone(),
            }),
            source_id: v.source_id.clone(),
            source_label: v.source_label.clone(),
            requested_date: v.requested_date,
            schedule_intent: v.schedule_intent,
            power_status_intent: v.power_status_intent,
            power_focus: v.power_focus.clone(),
            pending_group: v.pending_group.clone(),
            pending_address_query: v.pending_address_query.clone(),
        }
    }
}

impl From<AssistantStoredContextWire> for AssistantStoredContext {
    fn from(w: AssistantStoredContextWire) -> Self {
        Self {
            scope: w.scope,
            updated_at: w.updated_at,
            address: w.address.map(|a| AssistantAddressCandidate {
                source_id: a.source_id,
                settlement: a.settlement,
                street: a.street,
                building: a.building,
            }),
            owned_subscription_id: w.owned_subscription_id,
            group: w.group.map(|g| AssistantGroupCandidate {
                source_id: g.source_id,
                group: g.group,
            }),
            source_id: w.source_id,
            source_label: w.source_label,
            requested_date: w.requested_date,
            schedule_intent: w.schedule_intent,
            power_status_intent: w.power_status_intent,
            power_focus: w.power_focus,
            pending_group: w.pending_group,
            pending_address_query: w.pending_address_query,
        }
    }
}

/// Durable structured conversation context store (`assistant-conversation-context.db`).
#[derive(Debug, Default, Clone)]
pub struct AssistantConversationContextStore;

impl AssistantConversationContextStore {
    /// Resolves the SQLite path for the given data directory, returning `None` if structured context is disabled.
    pub fn path_for(
        data_directory: &Path,
        structured_context_hours: i32,
        history_turns: i32,
    ) -> Option<PathBuf> {
        if structured_context_hours <= 0 || history_turns <= 0 {
            return None;
        }
        Some(data_directory.join(ASSISTANT_CONTEXT_DB_FILE_NAME))
    }

    pub async fn load(
        database_path: &Path,
        user_id: i64,
        scope: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<AssistantStoredContext>> {
        let path = normalize_db_path(database_path)?;
        let expected_scope = scope.to_owned();
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let json: Option<String> = conn
                .query_row(
                    "SELECT context_json FROM assistant_context WHERE user_id = ?1 AND expires_at > ?2;",
                    params![user_id, now.timestamp()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(json) = json else {
                return Ok(None);
            };
            if json.len() > MAX_CONTEXT_JSON_LEN {
                return Ok(None);
            }
            let Ok(wire) = serde_json::from_str::<AssistantStoredContextWire>(&json) else {
                return Ok(None);
            };
            let value = AssistantStoredContext::from(wire);
            if value.scope != expected_scope || value.updated_at > now + Duration::minutes(1) {
                return Ok(None);
            }
            if !is_context_safe(&value) {
                return Ok(None);
            }
            Ok(Some(value))
        })
        .await
    }

    pub async fn save(
        database_path: &Path,
        user_id: i64,
        value: AssistantStoredContext,
        retention: Duration,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let now_ts = value.updated_at.timestamp();
            let expires_ts = (value.updated_at + retention).timestamp();
            let wire = AssistantStoredContextWire::from(&value);
            let json = serde_json::to_string(&wire)?;
            conn.execute(
                "DELETE FROM assistant_context WHERE expires_at <= ?1;",
                params![now_ts],
            )?;
            conn.execute(
                "INSERT INTO assistant_context(user_id,expires_at,context_json) VALUES(?1,?2,?3)
                 ON CONFLICT(user_id) DO UPDATE SET
                     expires_at = excluded.expires_at,
                     context_json = excluded.context_json;",
                params![user_id, expires_ts, json],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn delete(database_path: &Path, user_id: i64) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            if !path.exists() {
                return Ok(());
            }
            let conn = open_and_init(&path)?;
            conn.execute(
                "DELETE FROM assistant_context WHERE user_id = ?1;",
                params![user_id],
            )?;
            Ok(())
        })
        .await
    }
}

fn is_safe_str(text: Option<&str>, max_chars: usize) -> bool {
    match text {
        None => true,
        Some(s) => s.chars().count() <= max_chars && !s.chars().any(char::is_control),
    }
}

fn is_context_safe(value: &AssistantStoredContext) -> bool {
    if !is_safe_str(value.source_id.as_deref(), 64)
        || !is_safe_str(value.source_label.as_deref(), 256)
        || !is_safe_str(value.pending_group.as_deref(), 32)
        || !is_safe_str(value.pending_address_query.as_deref(), 1000)
    {
        return false;
    }
    if matches!(value.owned_subscription_id, Some(id) if id <= 0) {
        return false;
    }
    if let Some(addr) = &value.address {
        if !is_safe_str(Some(&addr.source_id), 64)
            || !is_safe_str(Some(&addr.settlement), 512)
            || !is_safe_str(Some(&addr.street), 512)
            || !is_safe_str(Some(&addr.building), 512)
        {
            return false;
        }
    }
    if let Some(grp) = &value.group {
        if !is_safe_str(Some(&grp.source_id), 64) || !is_safe_str(Some(&grp.group), 32) {
            return false;
        }
    }
    true
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = open_rw_create(path, 2_000, false)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS assistant_context (
            user_id INTEGER PRIMARY KEY,
            expires_at INTEGER NOT NULL,
            context_json TEXT NOT NULL
        );",
    )?;
    Ok(conn)
}
