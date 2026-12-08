//! Read-only bot-state snapshot reader and Data API migration planner.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/DtekDataApiMigrationPlanner.cs`.
//! Reads a consistent SQLite snapshot (including committed WAL frames) without running any
//! schema migrations, produces deterministic `snapshot_sha256` + `source_file_sha256`,
//! groups personal addresses by owner, identifies retained local bindings, and reports blockers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{BotLogicError, BotResult};

const MAX_TELEGRAM_OWNER_ID_EXCLUSIVE: i64 = 4_503_599_627_370_496; // 2^52

const SUPPORTED_SOURCES: &[&str] = &[
    "dtek-kyiv",
    "dtek-kyiv-oblast",
    "dtek-dnipro",
    "dtek-odesa",
    "dtek-donetsk",
];

const EXPORT_TABLES: &[&str] = &[
    "bot_state_meta",
    "user_preferences",
    "setup_sessions",
    "setup_session_list_items",
    "subscriptions",
    "subscription_day_messages",
    "subscription_change_history",
    "source_sync_regions",
];

const SNAPSHOT_NOTE: &str = "Read-only SQLite transaction includes committed WAL data. File SHA256 describes the main file, while snapshot SHA256 describes the consistent exported rows. Use an explicit backup copy and retain WAL files when copying a live database.";

/// Operator decisions JSON (`--decisions-file`), rejecting unknown fields (`deny_unknown_fields`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DtekDataApiMigrationDecisions {
    #[serde(default)]
    pub deferred_subscriptions: BTreeMap<String, String>,
    #[serde(default)]
    pub source_aliases: BTreeMap<String, String>,
}

/// Migration issue or warning entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtekDataApiMigrationIssue {
    pub code: String,
    pub legacy_subscription_id: Option<String>,
    pub message: String,
}

/// Binding intentionally retained locally in the bot without central personal-address import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtekDataApiRetainedBinding {
    pub legacy_subscription_id: String,
    pub reason_code: String,
    pub reason: String,
}

/// Unique personal address to import under a single Telegram owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtekDataApiMigrationAddress {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
    pub external_ids: Vec<String>,
}

/// Grouped migration addresses for one Telegram owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtekDataApiMigrationOwner {
    pub telegram_id: i64,
    pub addresses: Vec<DtekDataApiMigrationAddress>,
    pub estimated_default_quota_exceeded: bool,
}

/// Complete migration plan produced from a read-only SQLite snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DtekDataApiMigrationPlan {
    pub format_version: u32,
    pub source_database: String,
    pub source_file_sha256: String,
    pub snapshot_sha256: String,
    pub wal_present: bool,
    pub snapshot_note: String,
    pub tables: BTreeMap<String, Vec<BTreeMap<String, serde_json::Value>>>,
    pub decisions: DtekDataApiMigrationDecisions,
    pub owners: Vec<DtekDataApiMigrationOwner>,
    pub issues: Vec<DtekDataApiMigrationIssue>,
    pub warnings: Vec<DtekDataApiMigrationIssue>,
    pub retained_bindings: Vec<DtekDataApiRetainedBinding>,
    pub can_preview: bool,
}

fn built_in_region_source(region: &str) -> Option<&'static str> {
    match region.to_ascii_lowercase().as_str() {
        "kyiv" | "k" => Some("dtek-kyiv"),
        "kyiv_obl" => Some("dtek-kyiv-oblast"),
        "dnipro" => Some("dtek-dnipro"),
        "odesa" => Some("dtek-odesa"),
        "donetsk" => Some("dtek-donetsk"),
        _ => None,
    }
}

/// Validates operator decisions before reading the database.
pub fn validate_decisions(decisions: &DtekDataApiMigrationDecisions) -> BotResult<()> {
    for (id, reason) in &decisions.deferred_subscriptions {
        if id.trim().is_empty() || reason.trim().is_empty() {
            return Err(BotLogicError::InvalidInput(
                "Every deferred subscription needs its exact legacy ID and an explicit reason."
                    .to_string(),
            ));
        }
    }
    for (region, source) in &decisions.source_aliases {
        let supported = SUPPORTED_SOURCES.contains(&source.as_str());
        let overrides_builtin =
            built_in_region_source(region).is_some_and(|builtin| builtin != source.as_str());
        if region.trim().is_empty()
            || !supported
            || region.eq_ignore_ascii_case("mykolaiv_obl")
            || overrides_builtin
        {
            return Err(BotLogicError::InvalidInput(
                "Source aliases must map a custom DTEK region to a supported source and cannot override an existing provider mapping."
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// Async entry point: runs SQLite snapshot read & file hashing on `spawn_blocking`.
pub async fn read_migration_plan(
    database_path: PathBuf,
    decisions: Option<DtekDataApiMigrationDecisions>,
) -> BotResult<DtekDataApiMigrationPlan> {
    tokio::task::spawn_blocking(move || read_migration_plan_sync(&database_path, decisions))
        .await
        .map_err(|err| BotLogicError::Storage(format!("migration planner task failed: {err}")))?
}

/// Synchronous implementation executed on a blocking thread.
pub fn read_migration_plan_sync(
    database_path: &Path,
    decisions: Option<DtekDataApiMigrationDecisions>,
) -> BotResult<DtekDataApiMigrationPlan> {
    let decisions = decisions.unwrap_or_default();
    validate_decisions(&decisions)?;

    let full_path = if database_path.is_absolute() {
        database_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| BotLogicError::Storage(e.to_string()))?
            .join(database_path)
    };
    if !full_path.exists() {
        return Err(BotLogicError::InvalidInput(
            "The explicitly supplied bot-state database does not exist.".to_string(),
        ));
    }

    let before_hash = file_sha256_lower(&full_path)?;
    let mut tables: BTreeMap<String, Vec<BTreeMap<String, serde_json::Value>>> = BTreeMap::new();

    {
        let conn = Connection::open_with_flags(
            &full_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .map_err(|e| BotLogicError::Storage(format!("open read-only sqlite failed: {e}")))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(|e| BotLogicError::Storage(e.to_string()))?;
        conn.execute_batch("BEGIN DEFERRED;")
            .map_err(|e| BotLogicError::Storage(e.to_string()))?;

        let mut existing_tables = HashSet::new();
        {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table';")
                .map_err(|e| BotLogicError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| BotLogicError::Storage(e.to_string()))?;
            for name in rows {
                existing_tables.insert(name.map_err(|e| BotLogicError::Storage(e.to_string()))?);
            }
        }

        if !existing_tables.contains("subscriptions") {
            let _ = conn.execute_batch("ROLLBACK;");
            return Err(BotLogicError::InvalidInput(
                "The supplied database has no relational subscriptions table; export legacy JSON separately first."
                    .to_string(),
            ));
        }

        for &table in EXPORT_TABLES {
            if !existing_tables.contains(table) {
                continue;
            }
            let sql = format!("SELECT * FROM \"{table}\";");
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| BotLogicError::Storage(e.to_string()))?;
            let col_names: Vec<String> = stmt
                .column_names()
                .into_iter()
                .map(str::to_string)
                .collect();
            let mut rows_out = Vec::new();
            let mut query = stmt
                .query([])
                .map_err(|e| BotLogicError::Storage(e.to_string()))?;
            while let Some(row) = query
                .next()
                .map_err(|e| BotLogicError::Storage(e.to_string()))?
            {
                let mut map = BTreeMap::new();
                for (idx, col) in col_names.iter().enumerate() {
                    let val = match row
                        .get_ref(idx)
                        .map_err(|e| BotLogicError::Storage(e.to_string()))?
                    {
                        ValueRef::Null => serde_json::Value::Null,
                        ValueRef::Integer(v) => serde_json::Value::from(v),
                        ValueRef::Real(v) => serde_json::json!(v),
                        ValueRef::Text(bytes) => {
                            serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned())
                        }
                        ValueRef::Blob(bytes) => serde_json::Value::String(hex::encode(bytes)),
                    };
                    map.insert(col.clone(), val);
                }
                rows_out.push(map);
            }
            rows_out.sort_by(|left, right| {
                let l = serde_json::to_string(left).unwrap_or_default();
                let r = serde_json::to_string(right).unwrap_or_default();
                l.cmp(&r)
            });
            tables.insert(table.to_string(), rows_out);
        }

        conn.execute_batch("COMMIT;")
            .map_err(|e| BotLogicError::Storage(e.to_string()))?;
    }

    let after_hash = file_sha256_lower(&full_path)?;
    let snapshot_bytes = serde_json::to_vec(&tables)
        .map_err(|e| BotLogicError::Storage(format!("serialize snapshot failed: {e}")))?;
    let snapshot_sha256 = hex::encode(Sha256::digest(&snapshot_bytes));
    let mut wal_os = full_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_present = PathBuf::from(wal_os).exists();

    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    let mut retained_bindings = Vec::new();

    if before_hash != after_hash {
        issues.push(DtekDataApiMigrationIssue {
            code: "source_changed".to_string(),
            legacy_subscription_id: None,
            message: "The database file changed during export. Use a fresh consistent backup copy."
                .to_string(),
        });
    }

    let empty_vec = Vec::new();
    let bindings = tables.get("subscriptions").unwrap_or(&empty_vec);
    let ids: HashSet<String> = bindings
        .iter()
        .map(|row| row_text(row, "subscription_id"))
        .collect();
    for deferred_id in decisions.deferred_subscriptions.keys() {
        if !ids.contains(deferred_id) {
            issues.push(DtekDataApiMigrationIssue {
                code: "unknown_deferred_id".to_string(),
                legacy_subscription_id: Some(deferred_id.clone()),
                message: "Decision refers to a subscription absent from this snapshot.".to_string(),
            });
        }
    }

    #[derive(Hash, PartialEq, Eq)]
    struct AddressKey {
        source_id: String,
        settlement: String,
        street: String,
        building: String,
    }

    let mut owners_map: BTreeMap<i64, HashMap<AddressKey, DtekDataApiMigrationAddress>> =
        BTreeMap::new();

    for row in bindings {
        let id = row_text(row, "subscription_id");
        if let Some(reason) = decisions.deferred_subscriptions.get(&id) {
            retained_bindings.push(DtekDataApiRetainedBinding {
                legacy_subscription_id: id,
                reason_code: "operator_deferred".to_string(),
                reason: reason.clone(),
            });
            continue;
        }
        let street = row_text(row, "street");
        let house = row_text(row, "house");
        if row_number(row, "is_all_groups_subscription") != 0
            || (house.trim().is_empty() && !row_text(row, "manual_group_key").trim().is_empty())
        {
            retained_bindings.push(DtekDataApiRetainedBinding {
                legacy_subscription_id: id,
                reason_code: "regional_group".to_string(),
                reason: "Group-only/all-groups publication stays in the bot and consumes no personal-address quota.".to_string(),
            });
            continue;
        }

        let owner = row_number(row, "owner_user_id");
        if owner <= 0 || owner >= MAX_TELEGRAM_OWNER_ID_EXCLUSIVE {
            issues.push(DtekDataApiMigrationIssue {
                code: if owner <= 0 {
                    "owner_missing".to_string()
                } else {
                    "owner_invalid".to_string()
                },
                legacy_subscription_id: Some(id),
                message: "A Telegram owner ID between 1 and 2^52-1 is required; chat IDs do not establish ownership.".to_string(),
            });
            continue;
        }

        let region = row_text(row, "region_id");
        let source = built_in_region_source(&region)
            .map(str::to_string)
            .or_else(|| {
                decisions
                    .source_aliases
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&region))
                    .map(|(_, v)| v.clone())
            });
        let Some(source) = source else {
            issues.push(DtekDataApiMigrationIssue {
                code: if region.eq_ignore_ascii_case("mykolaiv_obl") {
                    "unsupported_address_provider".to_string()
                } else {
                    "unknown_region".to_string()
                },
                legacy_subscription_id: Some(id),
                message: "No confirmed DTEK address mapping exists for this region. Keep it local through an explicit deferral.".to_string(),
            });
            continue;
        };

        let settlement = if source == "dtek-kyiv" {
            String::new()
        } else {
            row_text(row, "city")
        };
        let invalid_address = (!street.is_empty() && street.trim().is_empty())
            || (source == "dtek-kyiv" && street.is_empty())
            || house.trim().is_empty()
            || (source != "dtek-kyiv" && settlement.trim().is_empty())
            || id.is_empty()
            || id.len() > 128;
        if invalid_address {
            issues.push(DtekDataApiMigrationIssue {
                code: "invalid_address".to_string(),
                legacy_subscription_id: Some(id),
                message: "A complete exact provider address and legacy ID of 1–128 characters are required.".to_string(),
            });
            continue;
        }

        let key = AddressKey {
            source_id: source.clone(),
            settlement: settlement.clone(),
            street: street.clone(),
            building: house.clone(),
        };
        let addresses = owners_map.entry(owner).or_default();
        let entry = addresses.entry(key).or_insert_with(|| {
            let label = row_text(row, "address_label");
            let mut cleaned = String::new();
            let mut utf16_len = 0usize;
            for ch in label.chars() {
                if ch.is_control() {
                    continue;
                }
                let unit_len = ch.len_utf16();
                if utf16_len + unit_len > 100 {
                    break;
                }
                cleaned.push(ch);
                utf16_len += unit_len;
            }
            let short_label = cleaned.trim().to_string();
            if short_label != label.trim() {
                warnings.push(DtekDataApiMigrationIssue {
                    code: "label_shortened".to_string(),
                    legacy_subscription_id: Some(id.clone()),
                    message: "Only the API label was limited to 100 characters; the original label remains in the manifest.".to_string(),
                });
            }
            DtekDataApiMigrationAddress {
                source_id: source,
                settlement,
                street,
                building: house,
                label: short_label,
                enabled: false,
                external_ids: Vec::new(),
            }
        });
        entry.enabled |= row_number(row, "enabled") != 0;
        entry.external_ids.push(id);
    }

    let mut owners = Vec::with_capacity(owners_map.len());
    for (telegram_id, addr_map) in owners_map {
        let mut sorted: Vec<DtekDataApiMigrationAddress> = addr_map.into_values().collect();
        sorted.sort_by(|a, b| {
            a.source_id
                .cmp(&b.source_id)
                .then_with(|| a.settlement.cmp(&b.settlement))
                .then_with(|| a.street.cmp(&b.street))
                .then_with(|| a.building.cmp(&b.building))
        });
        for addr in &mut sorted {
            addr.external_ids.sort();
        }
        let estimated_default_quota_exceeded = sorted.len() > 3;
        owners.push(DtekDataApiMigrationOwner {
            telegram_id,
            addresses: sorted,
            estimated_default_quota_exceeded,
        });
    }

    let can_preview = issues.is_empty();
    Ok(DtekDataApiMigrationPlan {
        format_version: 1,
        source_database: full_path.to_string_lossy().into_owned(),
        source_file_sha256: before_hash,
        snapshot_sha256,
        wal_present,
        snapshot_note: SNAPSHOT_NOTE.to_string(),
        tables,
        decisions,
        owners,
        issues,
        warnings,
        retained_bindings,
        can_preview,
    })
}

fn file_sha256_lower(path: &Path) -> BotResult<String> {
    let mut file = File::open(path).map_err(|e| BotLogicError::Storage(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| BotLogicError::Storage(e.to_string()))?;
        if n == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..n) {
            hasher.update(chunk);
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Reads a stringified column value from an exported migration table row.
#[must_use]
pub fn row_text(row: &BTreeMap<String, serde_json::Value>, key: &str) -> String {
    match row.get(key) {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Reads an integer column value from an exported migration table row (default `0`).
#[must_use]
pub fn row_number(row: &BTreeMap<String, serde_json::Value>, key: &str) -> i64 {
    match row.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn planner_reads_snapshot_groups_addresses_and_flags_mykolaiv_without_deferral() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE subscriptions (
                subscription_id TEXT PRIMARY KEY,
                owner_user_id INTEGER NOT NULL,
                region_id TEXT NOT NULL,
                city TEXT NOT NULL,
                street TEXT NOT NULL,
                house TEXT NOT NULL,
                address_label TEXT NOT NULL,
                manual_group_key TEXT,
                is_all_groups_subscription INTEGER NOT NULL DEFAULT 0,
                enabled INTEGER NOT NULL DEFAULT 1
            );
            INSERT INTO subscriptions VALUES ('S1', 100, 'kyiv', 'Київ', 'Хрещатик', '1', 'Київ, Хрещатик 1', NULL, 0, 1);
            INSERT INTO subscriptions VALUES ('S2', 100, 'kyiv', 'Київ', 'Хрещатик', '1', 'Київ, Хрещатик 1', NULL, 0, 0);
            INSERT INTO subscriptions VALUES ('S3', 100, 'dnipro', '', '', '', 'Дніпро група 1.1', 'GPV1.1', 0, 1);
            INSERT INTO subscriptions VALUES ('S4', 100, 'mykolaiv_obl', 'Миколаїв', 'Соборна', '5', 'Миколаїв 5', NULL, 0, 1);",
        )
        .unwrap();
        drop(conn);

        let plan = read_migration_plan_sync(&db_path, None).unwrap();
        assert!(!plan.can_preview);
        assert_eq!(plan.owners.len(), 1);
        assert_eq!(plan.owners[0].addresses.len(), 1);
        assert_eq!(plan.owners[0].addresses[0].source_id, "dtek-kyiv");
        assert_eq!(plan.owners[0].addresses[0].settlement, "");
        assert!(plan.owners[0].addresses[0].enabled);
        assert_eq!(plan.owners[0].addresses[0].external_ids, vec!["S1", "S2"]);
        assert_eq!(plan.retained_bindings.len(), 1);
        assert_eq!(plan.retained_bindings[0].reason_code, "regional_group");
        assert_eq!(plan.issues.len(), 1);
        assert_eq!(plan.issues[0].code, "unsupported_address_provider");

        // Deferring S4 makes the plan previewable.
        let mut decisions = DtekDataApiMigrationDecisions::default();
        decisions
            .deferred_subscriptions
            .insert("S4".into(), "Keep Mykolaiv local".into());
        let plan2 = read_migration_plan_sync(&db_path, Some(decisions)).unwrap();
        assert!(plan2.can_preview);
        assert_eq!(plan2.retained_bindings.len(), 2);
    }
}
