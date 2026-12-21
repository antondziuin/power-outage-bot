use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ============================================================================
// Local Data API SQLite state models (`Models/BotDataApiState.cs`)
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDataApiBinding {
    pub bot_id: i64,
    pub legacy_subscription_id: String,
    pub telegram_user_id: i64,
    pub user_subscription_id: i64,
    pub address_id: Option<String>,
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub last_synchronized_at_utc: DateTime<Utc>,
    pub mapping_generation: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDataApiBindingParity {
    pub group_matched: Option<bool>,
    pub outage_matched: Option<bool>,
    pub today_matched: Option<bool>,
    pub tomorrow_matched: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDataApiBindingCutoverState {
    pub api_base_url: String,
    pub binding: BotDataApiBinding,
    pub configuration_fingerprint: String,
    pub ready: bool,
    pub reason: String,
    pub parity: BotDataApiBindingParity,
    pub last_checked_at_utc: DateTime<Utc>,
    pub activated_at_utc: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDataApiTelegramTransition {
    pub bot_id: i64,
    pub telegram_user_id: i64,
    pub blocked: bool,
    pub occurred_at_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDataApiStatusClaim {
    pub bot_id: i64,
    pub telegram_user_id: i64,
    pub generation: i64,
    pub blocked: bool,
    pub occurred_at_utc: DateTime<Utc>,
    pub attempts: i32,
    pub lease_token: String,
    pub lease_until_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum BotDataApiBootstrapPhase {
    #[default]
    Pending,
    Registered,
    Active,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDataApiBootstrapCheckpoint {
    pub format_version: i32,
    pub api_base_url: String,
    pub bot_id: i64,
    pub bootstrap_id: String,
    pub snapshot_hash: String,
    pub pending_snapshot_json: String,
    pub phase: BotDataApiBootstrapPhase,
    pub created_at_utc: DateTime<Utc>,
    pub registered_at_utc: Option<DateTime<Utc>>,
    pub activated_at_utc: Option<DateTime<Utc>>,
    pub submission_attempts: i32,
    pub last_submission_at_utc: Option<DateTime<Utc>>,
}

// ============================================================================
// Central DTEK Data API HTTP DTOs (snake_case, matching `DtekDataApi*.cs`)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiUserProfile {
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub language_code: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiUser {
    pub id: i64,
    pub telegram_id: i64,
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub language_code: String,
    pub address_limit: i32,
    pub address_count: i32,
    pub enabled: bool,
    pub telegram_blocked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DtekDataApiSubscriptionCreate {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DtekDataApiSubscriptionUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiTelegramCompat {
    pub version: i32,
    pub verified: bool,
    pub outage_type: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiDataStatus {
    pub status: String,
    pub message: String,
    pub reason_code: Option<String>,
    /// True only if the individual street was skipped while the regional queue paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_deferred: Option<bool>,
    pub reason: Option<String>,
    pub last_attempt_at: Option<String>,
    pub retry_not_before: Option<String>,
    pub retry_after_seconds: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiScheduleSource {
    pub kind: String,
    pub name: String,
    pub url: Option<String>,
    pub updated_at: Option<String>,
    pub checked_at: Option<String>,
    pub confirmed: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiReferenceLine {
    pub id: String,
    pub label: String,
    pub group: String,
    pub group_name: Option<String>,
    pub schedule: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiScheduleFallback {
    pub status: String,
    pub groups: Vec<String>,
    pub group_confirmed: bool,
    pub group_source: Option<DtekDataApiScheduleSource>,
    pub schedule_source: Option<DtekDataApiScheduleSource>,
    pub display_schedule: bool,
    pub lines: Vec<DtekDataApiReferenceLine>,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiCatalogPresence {
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiSubscription {
    pub id: i64,
    pub user_subscription_id: i64,
    pub address_id: Option<String>,
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
    pub monitoring_active: bool,
    pub state: Option<Value>,
    pub observed_at: Option<String>,
    pub last_checked_at: Option<String>,
    pub is_stale: bool,
    pub availability: Option<String>,
    pub data_status: Option<DtekDataApiDataStatus>,
    pub schedule_fallback: Option<DtekDataApiScheduleFallback>,
    pub catalog_presence: Option<DtekDataApiCatalogPresence>,
    pub telegram_compat: Option<DtekDataApiTelegramCompat>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiSubscriptionsPage {
    pub user: DtekDataApiUser,
    pub subscriptions: Vec<DtekDataApiSubscription>,
    pub total: i32,
    pub next_offset: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiSubscriptionCreateResult {
    pub pending: bool,
    pub subscription: Option<DtekDataApiSubscription>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiSettlementsPage {
    pub source_id: String,
    pub settlements: Vec<String>,
    pub total: i32,
    pub next_offset: Option<i32>,
    pub required: bool,
    pub catalog_revision: i64,
    pub reads_use_cache: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiStreetsPage {
    pub source_id: String,
    pub settlement: String,
    pub streets: Vec<String>,
    pub total: i32,
    pub next_offset: Option<i32>,
    pub street_optional: bool,
    pub catalog_revision: i64,
    pub reads_use_cache: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiBuildingsPage {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub buildings: Vec<String>,
    pub unconfirmed_buildings: Vec<String>,
    pub total: i32,
    pub next_offset: Option<i32>,
    pub reads_use_cache: bool,
    pub pending: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiBotMetadata {
    pub bot_id: Option<i64>,
    pub username: String,
    pub shared_subscriptions: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiRegionSchedule {
    pub source_id: String,
    pub region: String,
    pub affiliation: String,
    pub source_url: String,
    pub snapshot_id: i64,
    pub observed_at: String,
    pub last_checked_at: Option<String>,
    pub schedule_source: Option<DtekDataApiScheduleSource>,
    pub is_stale: bool,
    pub fact: Value,
    pub preset: Value,
    pub messages: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiStreetWatch {
    pub id: String,
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub expires_at: Option<String>,
}

// ============================================================================
// Bootstrap & Import DTOs (`DtekDataApiBootstrap.cs`, `DtekDataApiImport.cs`)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiBootstrapRequest {
    pub bootstrap_id: String,
    pub bot_id: i64,
    pub owners: Vec<DtekDataApiBootstrapOwner>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiBootstrapOwner {
    pub telegram_id: i64,
    pub addresses: Vec<DtekDataApiImportAddress>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiBootstrapStatus {
    pub completed: bool,
    pub bot_id: Option<i64>,
    pub bootstrap_id: Option<String>,
    pub result: Option<DtekDataApiBootstrapResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiBootstrapResult {
    pub owners: Vec<DtekDataApiImportResult>,
    pub owners_count: i32,
    pub personal_addresses_count: i32,
    pub legacy_bindings_count: i32,
    pub limits_increased_count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DtekDataApiImportRequest {
    pub dry_run: bool,
    pub addresses: Vec<DtekDataApiImportAddress>,
}

impl Default for DtekDataApiImportRequest {
    fn default() -> Self {
        Self {
            dry_run: true,
            addresses: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DtekDataApiImportAddress {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
    pub external_ids: Vec<String>,
}

impl Default for DtekDataApiImportAddress {
    fn default() -> Self {
        Self {
            source_id: String::new(),
            settlement: String::new(),
            street: String::new(),
            building: String::new(),
            label: String::new(),
            enabled: true,
            external_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiImportIssue {
    pub code: String,
    pub source_id: Option<String>,
    pub settlement: Option<String>,
    pub street: Option<String>,
    pub building: Option<String>,
    pub external_id: Option<String>,
    pub address_limit: Option<i32>,
    pub resulting_address_count: Option<i32>,
    pub external_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiImportedSubscription {
    pub external_ids: Vec<String>,
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
    pub user_subscription_id: Option<i64>,
    pub address_id: Option<String>,
    pub action: String,
    pub catalog_presence: Option<DtekDataApiCatalogPresence>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiImportResult {
    pub telegram_id: i64,
    pub user_id: Option<i64>,
    pub dry_run: bool,
    pub can_apply: bool,
    pub address_limit: i32,
    pub existing_address_count: i32,
    pub resulting_address_count: i32,
    pub issues: Vec<DtekDataApiImportIssue>,
    pub subscriptions: Vec<DtekDataApiImportedSubscription>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct DtekDataApiTelegramStatusResult {
    pub user_id: i64,
    pub telegram_id: i64,
    pub blocked: bool,
    pub blocked_at: Option<String>,
    pub paused_subscriptions: i32,
}
