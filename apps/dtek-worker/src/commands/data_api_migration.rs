//! `--data-api-migration` CLI mode: operator-invoked read-only export, dry-run preview,
//! and atomic per-owner central import with `migration-mapping.db` checkpointing.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/DtekDataApiMigrationCommand.cs`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use rusqlite::{params, Connection, OpenFlags};
use sha2::{Digest, Sha256};

use dtek_bot_logic::error::BotLogicError;
use dtek_bot_logic::migration_planner::{
    read_migration_plan, DtekDataApiMigrationDecisions, DtekDataApiMigrationOwner,
};
use dtek_bot_logic::ports::DataApiPort;
use dtek_core::models::{
    DtekDataApiImportAddress, DtekDataApiImportRequest, DtekDataApiImportResult,
};

const MAX_RATE_LIMIT_ATTEMPTS: u32 = 5;

/// Executes `--data-api-migration` using an injected Data API client factory and credential reader.
pub async fn run_with_client_factory<F, C>(
    args: &[String],
    client_factory: F,
    credential: Option<String>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32
where
    F: Fn(&str, &str) -> Result<C, BotLogicError>,
    C: DataApiPort,
{
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = writeln!(
            stdout,
            "--data-api-migration --state-database <explicit-backup-copy.db> --output-directory <new-directory> [--decisions-file <file.json>] [--base-url <https://power-api.example.invalid>] [--apply]"
        );
        let _ = writeln!(
            stdout,
            "Without --base-url: read-only export and local review. With --base-url: preview every owner. --apply requires all local decisions and all API previews to pass before the first central write."
        );
        let _ = writeln!(
            stdout,
            "Credential: DTEK_DATA_API_SERVICE_TOKEN environment variable only. No bot configuration is loaded."
        );
        return 0;
    }

    match run_inner(args, client_factory, credential, stdout, stderr).await {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(
                stderr,
                "Migration failed: {msg}. Review any reports in the output directory; no worker was started."
            );
            1
        }
    }
}

async fn run_inner<F, C>(
    args: &[String],
    client_factory: F,
    credential: Option<String>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<i32, String>
where
    F: Fn(&str, &str) -> Result<C, BotLogicError>,
    C: DataApiPort,
{
    let parsed = parse_args(args)?;
    let database_path = parsed.get("--state-database").ok_or_else(|| {
        "--state-database and --output-directory are required; use --help.".to_string()
    })?;
    let destination = parsed.get("--output-directory").ok_or_else(|| {
        "--state-database and --output-directory are required; use --help.".to_string()
    })?;
    let apply = parsed.contains_key("--apply");
    let base_url = parsed.get("--base-url").map(String::as_str);

    if apply && base_url.is_none() {
        return Err("--apply requires an explicit HTTPS --base-url.".to_string());
    }
    if let Some(raw_url) = base_url {
        validate_https_base_url(raw_url)?;
    }

    let decisions = if let Some(decisions_file) = parsed.get("--decisions-file") {
        let raw = tokio::fs::read_to_string(decisions_file)
            .await
            .map_err(|_| "IoException".to_string())?;
        serde_json::from_str::<DtekDataApiMigrationDecisions>(&raw)
            .map_err(|e| format!("Invalid decisions JSON: {e}"))?
    } else {
        DtekDataApiMigrationDecisions::default()
    };

    let output_dir = absolutize(Path::new(destination))?;
    if output_dir.exists() {
        return Err(
            "Output directory must be new; existing files are never overwritten.".to_string(),
        );
    }

    let plan = read_migration_plan(PathBuf::from(database_path), Some(decisions))
        .await
        .map_err(|e| match e {
            BotLogicError::InvalidInput(msg) => msg,
            other => other.kind_name().to_string(),
        })?;

    tokio::fs::create_dir_all(&output_dir)
        .await
        .map_err(|_| "IoException".to_string())?;
    write_json_pretty(&output_dir.join("manifest.json"), &plan).await?;
    write_json_pretty(
        &output_dir.join("migration-plan.json"),
        &serde_json::json!({
            "format_version": plan.format_version,
            "source_database": plan.source_database,
            "source_file_sha256": plan.source_file_sha256,
            "snapshot_sha256": plan.snapshot_sha256,
            "wal_present": plan.wal_present,
            "snapshot_note": plan.snapshot_note,
            "decisions": plan.decisions,
            "owners": plan.owners,
            "issues": plan.issues,
            "warnings": plan.warnings,
            "retained_bindings": plan.retained_bindings,
            "can_preview": plan.can_preview,
            "quota_note": "The local >3 flag is an estimate. Only API preview knows each existing user's administrator-assigned limit and current address count."
        }),
    )
    .await?;

    let original_bindings = plan.tables.get("subscriptions").map_or(0, Vec::len);
    let unique_addresses: usize = plan.owners.iter().map(|o| o.addresses.len()).sum();
    let _ = writeln!(
        stdout,
        "Exported {original_bindings} original bindings; {unique_addresses} unique personal addresses; {} local blockers; {} retained local bindings.",
        plan.issues.len(),
        plan.retained_bindings.len()
    );

    let Some(base_url) = base_url else {
        let _ = writeln!(
            stdout,
            "Offline review complete. No API calls or bot-state changes were made."
        );
        return Ok(if plan.can_preview { 0 } else { 2 });
    };

    let cred = credential.filter(|s| !s.is_empty()).ok_or_else(|| {
        "Set DTEK_DATA_API_SERVICE_TOKEN before connected preview or apply.".to_string()
    })?;
    let client = client_factory(base_url, &cred).map_err(|e| e.kind_name().to_string())?;

    let mut preflight_passed = plan.can_preview;
    for owner in &plan.owners {
        let req = build_import_request(owner, true);
        match import_with_rate_limit(&client, owner.telegram_id, &req, stdout).await {
            Ok(resp) => {
                write_json_pretty(
                    &output_dir.join(format!("api-preview-{}.json", owner.telegram_id)),
                    &resp,
                )
                .await?;
                preflight_passed &=
                    resp.can_apply && resp.dry_run && resp.telegram_id == owner.telegram_id;
            }
            Err(err) => {
                preflight_passed = false;
                let (classification, status_code, retry_after_secs) = extract_api_error_meta(&err);
                write_json_pretty(
                    &output_dir.join(format!("api-preview-{}.json", owner.telegram_id)),
                    &serde_json::json!({
                        "can_apply": false,
                        "error": "Preview request failed",
                        "error_type": err.kind_name(),
                        "classification": classification,
                        "status_code": status_code,
                        "retry_after_seconds": retry_after_secs,
                    }),
                )
                .await?;
            }
        }
    }

    if !apply {
        let _ = writeln!(
            stdout,
            "All eligible owners were previewed. Inspect api-preview files and local issues; no central changes were requested."
        );
        return Ok(if preflight_passed { 0 } else { 2 });
    }
    if !preflight_passed {
        let _ = writeln!(
            stderr,
            "Apply stopped before central writes: resolve local blockers and every API preview issue, then rerun into a new output directory."
        );
        return Ok(2);
    }

    let decisions_json =
        serde_json::to_string_pretty(&plan.decisions).map_err(|_| "JsonException".to_string())?;
    let fingerprint = hex::encode(Sha256::digest(
        format!("{}\n{decisions_json}", plan.snapshot_sha256).as_bytes(),
    ));
    let mapping_db_path = output_dir.join("migration-mapping.db");
    init_mapping_db(
        mapping_db_path.clone(),
        fingerprint.clone(),
        plan.snapshot_sha256.clone(),
        plan.source_file_sha256.clone(),
    )
    .await?;

    let mut completed = 0_usize;
    for owner in &plan.owners {
        let req = build_import_request(owner, false);
        let applied = import_with_rate_limit(&client, owner.telegram_id, &req, stdout).await;
        match applied {
            Ok(resp) => {
                write_json_pretty(
                    &output_dir.join(format!("api-applied-{}.json", owner.telegram_id)),
                    &resp,
                )
                .await?;
                if !resp.can_apply || resp.dry_run || resp.telegram_id != owner.telegram_id {
                    write_apply_stopped(
                        &output_dir,
                        completed,
                        owner.telegram_id,
                        "InvalidDataException",
                        None,
                        None,
                        None,
                    )
                    .await?;
                    let _ = writeln!(
                        stderr,
                        "Apply stopped after {completed} completed owners. Keep the mapping database and reports; rerun idempotently after resolving the failure."
                    );
                    return Ok(1);
                }
                if let Err(err) = checkpoint_owner(
                    mapping_db_path.clone(),
                    owner.clone(),
                    resp,
                    fingerprint.clone(),
                )
                .await
                {
                    write_apply_stopped(
                        &output_dir,
                        completed,
                        owner.telegram_id,
                        &err,
                        None,
                        None,
                        None,
                    )
                    .await?;
                    let _ = writeln!(
                        stderr,
                        "Apply stopped after {completed} completed owners. Keep the mapping database and reports; rerun idempotently after resolving the failure."
                    );
                    return Ok(1);
                }
                completed += 1;
            }
            Err(err) => {
                let (classification, status_code, retry_after_secs) = extract_api_error_meta(&err);
                write_apply_stopped(
                    &output_dir,
                    completed,
                    owner.telegram_id,
                    err.kind_name(),
                    classification,
                    status_code,
                    retry_after_secs,
                )
                .await?;
                let _ = writeln!(
                    stderr,
                    "Apply stopped after {completed} completed owners. Keep the mapping database and reports; rerun idempotently after resolving the failure."
                );
                return Ok(1);
            }
        }
    }

    let _ = writeln!(
        stdout,
        "Applied {completed} owners; canonical IDs saved to migration-mapping.db. Original bot state and worker runtime were not changed."
    );
    Ok(0)
}

async fn write_apply_stopped(
    output_dir: &Path,
    completed: usize,
    failed_telegram_id: i64,
    error_type: &str,
    classification: Option<String>,
    status_code: Option<u16>,
    retry_after_secs: Option<u64>,
) -> Result<(), String> {
    write_json_pretty(
        &output_dir.join("apply-stopped.json"),
        &serde_json::json!({
            "completed_owners": completed,
            "failed_telegram_id": failed_telegram_id,
            "error_type": error_type,
            "classification": classification,
            "status_code": status_code,
            "retry_after_seconds": retry_after_secs,
            "recovery": "Completed owner mappings remain durable. Rerun the reviewed snapshot into a fresh output directory; central import is idempotent. A lost HTTP response may follow a committed import."
        }),
    )
    .await
}

async fn import_with_rate_limit<C: DataApiPort>(
    client: &C,
    telegram_id: i64,
    request: &DtekDataApiImportRequest,
    stdout: &mut impl Write,
) -> Result<DtekDataApiImportResult, BotLogicError> {
    for attempt in 1..=MAX_RATE_LIMIT_ATTEMPTS {
        match client.import_subscriptions(telegram_id, request).await {
            Ok(resp) => return Ok(resp),
            Err(BotLogicError::DataApi {
                status_code: Some(429),
                retry_after_secs,
                ..
            }) => {
                if attempt >= MAX_RATE_LIMIT_ATTEMPTS {
                    return Err(BotLogicError::DataApi {
                        classification: "rate_limit_retries_exhausted".into(),
                        status_code: Some(429),
                        retry_after_secs,
                        message: "rate limit retries exhausted".into(),
                    });
                }
                let wait_secs = retry_after_secs.unwrap_or(30).max(1);
                if wait_secs > 3600 {
                    return Err(BotLogicError::DataApi {
                        classification: "rate_limit_wait_too_long".into(),
                        status_code: Some(429),
                        retry_after_secs: Some(wait_secs),
                        message: "rate limit wait too long".into(),
                    });
                }
                let _ = writeln!(
                    stdout,
                    "API rate limit: waiting {wait_secs} seconds before attempt {}/{MAX_RATE_LIMIT_ATTEMPTS}.",
                    attempt + 1
                );
                tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            }
            Err(err) => return Err(err),
        }
    }
    Err(BotLogicError::DataApi {
        classification: "rate_limit_retries_exhausted".into(),
        status_code: Some(429),
        retry_after_secs: None,
        message: "rate limit retries exhausted".into(),
    })
}

async fn init_mapping_db(
    path: PathBuf,
    fingerprint: String,
    snapshot_sha: String,
    source_sha: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(|_| "SqliteException".to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE migration_inputs (input_fingerprint TEXT PRIMARY KEY, snapshot_sha256 TEXT NOT NULL, source_file_sha256 TEXT NOT NULL);
             CREATE TABLE migration_owners (telegram_id INTEGER PRIMARY KEY, input_fingerprint TEXT NOT NULL, response_json TEXT NOT NULL, completed_at_utc TEXT NOT NULL);
             CREATE TABLE subscription_mapping (legacy_subscription_id TEXT PRIMARY KEY, telegram_id INTEGER NOT NULL, user_subscription_id INTEGER NOT NULL, address_id TEXT, input_fingerprint TEXT NOT NULL);",
        )
        .map_err(|_| "SqliteException".to_string())?;
        conn.execute(
            "INSERT INTO migration_inputs VALUES (?1, ?2, ?3);",
            params![fingerprint, snapshot_sha, source_sha],
        )
        .map_err(|_| "SqliteException".to_string())?;
        Ok(())
    })
    .await
    .map_err(|_| "TaskJoinError".to_string())?
}

async fn checkpoint_owner(
    path: PathBuf,
    owner: DtekDataApiMigrationOwner,
    response: DtekDataApiImportResult,
    fingerprint: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let expected: HashSet<String> = owner
            .addresses
            .iter()
            .flat_map(|a| a.external_ids.iter().cloned())
            .collect();
        let mut seen = HashSet::new();
        let mut conn = Connection::open(&path).map_err(|_| "SqliteException".to_string())?;
        let tx = conn
            .transaction()
            .map_err(|_| "SqliteException".to_string())?;

        for sub in &response.subscriptions {
            let Some(user_sub_id) = sub.user_subscription_id.filter(|&id| id > 0) else {
                return Err("InvalidDataException".to_string());
            };
            for legacy_id in &sub.external_ids {
                if !expected.contains(legacy_id) || !seen.insert(legacy_id.clone()) {
                    return Err("InvalidDataException".to_string());
                }
                let Some(address) = owner
                    .addresses
                    .iter()
                    .find(|a| a.external_ids.iter().any(|id| id == legacy_id))
                else {
                    return Err("InvalidDataException".to_string());
                };
                if sub.source_id != address.source_id
                    || sub.settlement != address.settlement
                    || sub.street != address.street
                    || sub.building != address.building
                {
                    return Err("InvalidDataException".to_string());
                }
                tx.execute(
                    "INSERT INTO subscription_mapping VALUES (?1, ?2, ?3, ?4, ?5);",
                    params![
                        legacy_id,
                        owner.telegram_id,
                        user_sub_id,
                        sub.address_id,
                        fingerprint
                    ],
                )
                .map_err(|_| "SqliteException".to_string())?;
            }
        }
        if seen != expected {
            return Err("InvalidDataException".to_string());
        }
        let resp_json =
            serde_json::to_string_pretty(&response).map_err(|_| "JsonException".to_string())?;
        let now_str = dtek_core::time::format_iso8601_o(Utc::now());
        tx.execute(
            "INSERT INTO migration_owners VALUES (?1, ?2, ?3, ?4);",
            params![owner.telegram_id, fingerprint, resp_json, now_str],
        )
        .map_err(|_| "SqliteException".to_string())?;
        tx.commit().map_err(|_| "SqliteException".to_string())?;
        Ok(())
    })
    .await
    .map_err(|_| "TaskJoinError".to_string())?
}

fn build_import_request(
    owner: &DtekDataApiMigrationOwner,
    dry_run: bool,
) -> DtekDataApiImportRequest {
    DtekDataApiImportRequest {
        dry_run,
        addresses: owner
            .addresses
            .iter()
            .map(|a| DtekDataApiImportAddress {
                source_id: a.source_id.clone(),
                settlement: a.settlement.clone(),
                street: a.street.clone(),
                building: a.building.clone(),
                label: a.label.clone(),
                enabled: a.enabled,
                external_ids: a.external_ids.clone(),
            })
            .collect(),
    }
}

fn parse_args(args: &[String]) -> Result<HashMap<String, String>, String> {
    let mut result = HashMap::new();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg.eq_ignore_ascii_case("--data-api-migration") {
            index += 1;
            continue;
        }
        if arg == "--apply" {
            if result.insert(arg.clone(), "true".to_string()).is_some() {
                return Err("Duplicate --apply.".to_string());
            }
            index += 1;
            continue;
        }
        if !matches!(
            arg.as_str(),
            "--state-database" | "--output-directory" | "--base-url" | "--decisions-file"
        ) {
            return Err("Unknown migration argument; use --help.".to_string());
        }
        index += 1;
        let Some(val) = args.get(index) else {
            return Err("Missing or duplicate migration argument; use --help.".to_string());
        };
        if val.starts_with("--") || result.insert(arg.clone(), val.clone()).is_some() {
            return Err("Missing or duplicate migration argument; use --help.".to_string());
        }
        index += 1;
    }
    Ok(result)
}

fn validate_https_base_url(raw: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw).map_err(|_| {
        "--base-url must be an absolute HTTPS URL without credentials, query or fragment."
            .to_string()
    })?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "--base-url must be an absolute HTTPS URL without credentials, query or fragment."
                .to_string(),
        );
    }
    Ok(())
}

fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|_| "IoException".to_string())
    }
}

async fn write_json_pretty<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|_| "JsonException".to_string())?;
    tokio::fs::write(path, bytes)
        .await
        .map_err(|_| "IoException".to_string())
}

fn extract_api_error_meta(err: &BotLogicError) -> (Option<String>, Option<u16>, Option<u64>) {
    match err {
        BotLogicError::DataApi {
            classification,
            status_code,
            retry_after_secs,
            ..
        } => (
            Some(classification.clone()),
            *status_code,
            *retry_after_secs,
        ),
        _ => (None, None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtek_bot_logic::test_doubles::MockDataApiPort;
    use tempfile::TempDir;

    #[tokio::test]
    async fn offline_export_writes_manifest_and_plan() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("state.db");
        let conn = Connection::open(&db).unwrap();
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
            INSERT INTO subscriptions VALUES ('S1', 100, 'kyiv', 'Київ', 'Хрещатик', '1', 'Київ, Хрещатик 1', NULL, 0, 1);",
        )
        .unwrap();
        drop(conn);

        let out_dir = dir.path().join("export");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_client_factory(
            &[
                "--data-api-migration".into(),
                "--state-database".into(),
                db.to_string_lossy().into_owned(),
                "--output-directory".into(),
                out_dir.to_string_lossy().into_owned(),
            ],
            |_, _| Ok(MockDataApiPort::default()),
            None,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(out_dir.join("manifest.json").exists());
        assert!(out_dir.join("migration-plan.json").exists());
    }
}
