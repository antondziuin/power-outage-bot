//! Schedule audit export (`/schedaudit`), interactive & direct schedule replay
//! (`/schedreplay`, `/schedreplaylist`, `admin:rsubs`/`rrefresh`/`rrun`/`rc`/`rjson`/`rjc`),
//! and schedule cancellation backfill (`/schedbackfill_cancel`).
//!
//! Ported from `TelegramChannelOutageBotHostedService.ScheduleReplay.cs`
//! and `TelegramChannelOutageBotHostedService.ReplayLoading.cs`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tracing::warn;

use dtek_core::comparers::ordinal_ignore_case_cmp;
use dtek_core::display::{ScheduleCaptionBuilder, ScheduleNotificationTimeHelper};
use dtek_core::models::{
    BotPersistentState, ChannelSubscriptionState, PostAppearanceSettings,
    ResolvedAddressScheduleAddressStat, ResolvedAddressScheduleEntry,
};
use dtek_core::time::format_iso8601_o;

use crate::admin::{
    diagnostic_text, send_or_edit_inline_keyboard, send_private_text_safe,
    truncate_diagnostic_text, truncate_text_for_message, TELEGRAM_TEXT_SAFE_MAX_LEN,
};
use crate::error::BotResult;
use crate::outage_text::{
    attach_address_to_schedule_notification, build_manual_group_label,
    build_outage_info_change_key, extract_outage_info_change_key, has_outage_info_changed,
    normalize_outage_info_text, normalize_schedule_summary_for_strict_notification,
    prepend_schedule_update_banner, resolve_publish_day_label,
};
use crate::parsing::{
    build_png_file_name, compact_manage_selector, extract_outage_intervals,
    sanitize_file_name_part, sanitize_for_telegram_html,
};
use crate::ports::{
    BotPorts, BotRuntimeConfig, InlineButton, SendLane, SendPhotoRequest, SendTextRequest,
};
use crate::publication::{interactive_sync_target, public_address_label};
use crate::state::BotRuntimeState;

const AUDIT_DEFAULT_LIMIT: usize = 40;
const AUDIT_MAX_LIMIT: usize = 500;
const REPLAY_DEFAULT_LIMIT: usize = 120;
const REPLAY_MAX_LIMIT: usize = 500;
const REPLAY_MAX_MESSAGES: usize = 60;
const REPLAY_PAGE_SIZE: usize = 6;
const BACKFILL_DEFAULT_DAYS: i64 = 3;
const HISTORY_RETENTION_DAYS: i64 = 7;
const REPLAY_CATALOG_CACHE_TTL_SECS: i64 = 60;

/// Replay time window selected via inline buttons (`1d`, `2d`, `all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReplayWindow {
    LastDay,
    LastTwoDays,
    AllTime,
}

impl ReplayWindow {
    #[must_use]
    pub fn from_token(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "1d" => Some(Self::LastDay),
            "2d" => Some(Self::LastTwoDays),
            "all" => Some(Self::AllTime),
            _ => None,
        }
    }

    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::LastDay => "1d",
            Self::LastTwoDays => "2d",
            Self::AllTime => "all",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::LastDay => "за 1 день",
            Self::LastTwoDays => "за 2 дні",
            Self::AllTime => "за весь час",
        }
    }
}

/// Parsed arguments for `/schedaudit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleAuditArgs {
    pub limit: usize,
    pub subscription_key: Option<String>,
}

/// Parsed arguments for `/schedreplay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleReplayArgs {
    pub limit: usize,
    pub subscription_key: Option<String>,
    pub address_stream_id: Option<String>,
    pub target_chat_id: Option<String>,
    pub target_thread_id: Option<i32>,
}

/// Parsed arguments for `/schedbackfill_cancel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleBackfillCancelArgs {
    pub lookback_window: Duration,
    pub lookback_label: String,
    pub subscription_key: Option<String>,
    pub dry_run: bool,
}

/// Parsed callback payload for `admin:rrun:*` / `admin:rc:*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayRunPayload {
    pub subscription_key: String,
    pub address_stream_id: Option<String>,
    pub window: ReplayWindow,
    pub return_page: i32,
}

/// Parsed callback payload for `admin:rjson:*` / `admin:rjc:*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayJsonPayload {
    pub subscription_key: String,
    pub address_stream_id: Option<String>,
    pub return_page: i32,
}

/// One replayable address/subscription row rendered in `/schedreplaylist`.
#[derive(Debug, Clone)]
pub struct ReplayableSubscriptionSummary {
    pub subscription_key: String,
    pub address_label: String,
    pub address_stream_id: String,
    pub entry_count: i32,
    pub replayable_change_count: Option<i32>,
    pub first_captured_at_utc: Option<DateTime<Utc>>,
    pub last_captured_at_utc: Option<DateTime<Utc>>,
    pub resolve_raw_alias: bool,
}

/// Cached address catalog loaded from `resolved_address_schedules` audit DB.
#[derive(Debug, Clone)]
pub struct ReplayCatalogCache {
    pub db_path: String,
    pub loaded_at_utc: DateTime<Utc>,
    pub items: Vec<ReplayableSubscriptionSummary>,
    pub aliases: HashMap<String, String>,
}

/// Detected change between two consecutive resolved-schedule entries.
#[derive(Debug, Clone)]
pub struct ReplayDetectedChange {
    pub entry_id: i64,
    pub captured_at_utc: DateTime<Utc>,
    pub subscription_key: String,
    pub address_label: String,
    pub previous_group_key: String,
    pub current_group_key: String,
    pub group_changed: bool,
    pub schedule_change_details: Vec<ScheduleSlotsChangeDetail>,
    pub outage_info_changed: bool,
    pub previous_outage_info: Option<String>,
    pub current_outage_info: Option<String>,
    pub current_schedule_json: String,
}

/// One day's previous-vs-current schedule slots summary pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSlotsChangeDetail {
    pub day_epoch: i64,
    pub day_label: String,
    pub previous_summary: String,
    pub current_summary: String,
}

#[derive(Debug, Clone)]
struct ReplayScheduleImageRenderData {
    schedule_json: String,
    group_key: String,
    group_label: String,
    day_epochs: Vec<i64>,
}

#[derive(Debug, Clone)]
struct ReplayScheduleChangeEvent {
    entry_id: i64,
    captured_at_utc: DateTime<Utc>,
    subscription_key: String,
    address_label: String,
    message: String,
    image_render_data: Option<ReplayScheduleImageRenderData>,
}

#[derive(Debug, Default, Clone, Copy)]
struct ReplaySendStats {
    sent_messages: usize,
    failed_messages: usize,
    sent_images: usize,
    failed_images: usize,
}

// ── Pure argument & payload parsers ──────────────────────────────────────────

/// Parses `/schedaudit [limit] [sub=<key>]`.
pub fn parse_schedule_audit_args(raw_args: &str) -> Result<ScheduleAuditArgs, String> {
    let mut limit = AUDIT_DEFAULT_LIMIT;
    let mut subscription_key: Option<String> = None;

    for token in raw_args.split_whitespace() {
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "sub=") {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err("Формат sub=... порожній.".to_string());
            }
            subscription_key = Some(trimmed.to_string());
            continue;
        }
        if let Ok(parsed) = token.parse::<i32>() {
            limit = parsed.clamp(1, AUDIT_MAX_LIMIT as i32) as usize;
            continue;
        }
        if subscription_key.is_none() {
            subscription_key = Some(token.trim().to_string());
            continue;
        }
        return Err(format!("Невідомий аргумент: {token}"));
    }

    Ok(ScheduleAuditArgs {
        limit,
        subscription_key,
    })
}

/// Parses `/schedreplay [limit] [sub=<key>] [addr=<hex>] [chat=<id>] [thread=<id>]`.
pub fn parse_schedule_replay_args(raw_args: &str) -> Result<ScheduleReplayArgs, String> {
    let mut limit = REPLAY_DEFAULT_LIMIT;
    let mut subscription_key: Option<String> = None;
    let mut address_stream_id: Option<String> = None;
    let mut target_chat_id: Option<String> = None;
    let mut target_thread_id: Option<i32> = None;

    for token in raw_args.split_whitespace() {
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "sub=") {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err("Формат sub=... порожній.".to_string());
            }
            subscription_key = Some(trimmed.to_string());
            continue;
        }
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "chat=") {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err("Формат chat=... порожній.".to_string());
            }
            target_chat_id = Some(trimmed.to_string());
            continue;
        }
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "addr=") {
            let Some(stream_id) = normalize_replay_address_stream_id(Some(val)) else {
                return Err("addr=... має містити hex stream-id адреси.".to_string());
            };
            address_stream_id = Some(stream_id);
            continue;
        }
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "thread=") {
            let Ok(tid) = val.trim().parse::<i32>() else {
                return Err("thread=... має бути додатнім числом.".to_string());
            };
            if tid <= 0 {
                return Err("thread=... має бути додатнім числом.".to_string());
            }
            target_thread_id = Some(tid);
            continue;
        }
        if let Ok(parsed) = token.parse::<i32>() {
            limit = parsed.clamp(1, REPLAY_MAX_LIMIT as i32) as usize;
            continue;
        }
        if subscription_key.is_none() {
            subscription_key = Some(token.trim().to_string());
            continue;
        }
        return Err(format!("Невідомий аргумент: {token}"));
    }

    Ok(ScheduleReplayArgs {
        limit,
        subscription_key,
        address_stream_id,
        target_chat_id,
        target_thread_id,
    })
}

/// Parses `/schedbackfill_cancel [days=N | hours=N] [sub=ID] [dry | dry=0/1/true/false]`.
pub fn parse_schedule_backfill_cancel_args(
    raw_args: &str,
) -> Result<ScheduleBackfillCancelArgs, String> {
    let max_hours = HISTORY_RETENTION_DAYS * 24;
    let mut lookback_window = Duration::days(BACKFILL_DEFAULT_DAYS);
    let mut lookback_label = format!("{BACKFILL_DEFAULT_DAYS} дн.");
    let mut lookback_mode: Option<&'static str> = None;
    let mut subscription_key: Option<String> = None;
    let mut dry_run = false;

    for token in raw_args.split_whitespace() {
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "sub=") {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err("Формат sub=... порожній.".to_string());
            }
            subscription_key = Some(trimmed.to_string());
            continue;
        }
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "days=") {
            let Ok(days) = val.trim().parse::<i64>() else {
                return Err("days=... має бути числом.".to_string());
            };
            if lookback_mode == Some("hours") {
                return Err("Вкажіть або days=..., або hours=..., не обидва.".to_string());
            }
            let clamped = days.clamp(1, HISTORY_RETENTION_DAYS);
            lookback_mode = Some("days");
            lookback_window = Duration::days(clamped);
            lookback_label = format!("{clamped} дн.");
            continue;
        }
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "hours=") {
            let Ok(hours) = val.trim().parse::<i64>() else {
                return Err("hours=... має бути числом.".to_string());
            };
            if lookback_mode == Some("days") {
                return Err("Вкажіть або days=..., або hours=..., не обидва.".to_string());
            }
            let clamped = hours.clamp(1, max_hours);
            lookback_mode = Some("hours");
            lookback_window = Duration::hours(clamped);
            lookback_label = format!("{clamped} год.");
            continue;
        }
        if token.eq_ignore_ascii_case("dry") {
            dry_run = true;
            continue;
        }
        if let Some(val) = strip_prefix_ignore_ascii_case(token, "dry=") {
            let v = val.trim().to_ascii_lowercase();
            if v.is_empty() || matches!(v.as_str(), "1" | "true" | "yes" | "on") {
                dry_run = true;
                continue;
            }
            if matches!(v.as_str(), "0" | "false" | "no" | "off") {
                dry_run = false;
                continue;
            }
            return Err("dry=... має бути 0/1 або true/false.".to_string());
        }
        if let Ok(days) = token.parse::<i64>() {
            if lookback_mode == Some("hours") {
                return Err("Вкажіть або days=..., або hours=..., не обидва.".to_string());
            }
            let clamped = days.clamp(1, HISTORY_RETENTION_DAYS);
            lookback_mode = Some("days");
            lookback_window = Duration::days(clamped);
            lookback_label = format!("{clamped} дн.");
            continue;
        }
        if subscription_key.is_none() {
            subscription_key = Some(token.trim().to_string());
            continue;
        }
        return Err(format!("Невідомий аргумент: {token}"));
    }

    Ok(ScheduleBackfillCancelArgs {
        lookback_window,
        lookback_label,
        subscription_key,
        dry_run,
    })
}

/// Parameters for replaying a subscription's resolved schedule history over a time window.
#[derive(Debug, Clone, Copy)]
pub struct ReplayWindowRequest<'a> {
    pub admin_user_id: i64,
    pub subscription_key: &'a str,
    pub address_stream_id: Option<&'a str>,
    pub window: ReplayWindow,
    pub fallback_chat_id: i64,
    pub resolve_raw_alias: bool,
}

/// Parses `"<sub>|[<addr>|](1d|2d|all)|<page>"`.
#[must_use]
pub fn parse_replay_run_payload(payload: &str) -> Option<ReplayRunPayload> {
    let parts: Vec<&str> = payload.splitn(4, '|').map(str::trim).collect();
    match parts.as_slice() {
        [sub, addr_raw, win, page] if !sub.is_empty() => {
            let addr = normalize_replay_address_stream_id(Some(addr_raw))?;
            let window = ReplayWindow::from_token(win)?;
            let return_page = page.parse::<i32>().unwrap_or(0).max(0);
            Some(ReplayRunPayload {
                subscription_key: (*sub).to_string(),
                address_stream_id: Some(addr),
                window,
                return_page,
            })
        }
        [sub, win, page] if !sub.is_empty() => {
            let window = ReplayWindow::from_token(win)?;
            let return_page = page.parse::<i32>().unwrap_or(0).max(0);
            Some(ReplayRunPayload {
                subscription_key: (*sub).to_string(),
                address_stream_id: None,
                window,
                return_page,
            })
        }
        _ => None,
    }
}

/// Parses `"<sub>|[<addr>|]<page>"`.
#[must_use]
pub fn parse_replay_json_payload(payload: &str) -> Option<ReplayJsonPayload> {
    let parts: Vec<&str> = payload.splitn(3, '|').map(str::trim).collect();
    match parts.as_slice() {
        [sub, addr_raw, page] if !sub.is_empty() => {
            let addr = normalize_replay_address_stream_id(Some(addr_raw))?;
            let return_page = page.parse::<i32>().unwrap_or(0).max(0);
            Some(ReplayJsonPayload {
                subscription_key: (*sub).to_string(),
                address_stream_id: Some(addr),
                return_page,
            })
        }
        [sub, page] if !sub.is_empty() => {
            let return_page = page.parse::<i32>().unwrap_or(0).max(0);
            Some(ReplayJsonPayload {
                subscription_key: (*sub).to_string(),
                address_stream_id: None,
                return_page,
            })
        }
        _ => None,
    }
}

/// Computes the 16-char uppercase SHA-256 hex address stream ID matching `ResolveReplayAddressStreamId`.
#[must_use]
pub fn resolve_replay_address_stream_id(entry: &ResolvedAddressScheduleEntry) -> String {
    let house = entry
        .resolved_house_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(entry.house.as_str());
    let source = format!(
        "{}|{}|{}|{}",
        normalize_replay_address_part(&entry.region_id),
        normalize_replay_address_part(&entry.city),
        normalize_replay_address_part(&entry.street),
        normalize_replay_address_part(house),
    );
    let digest = Sha256::digest(source.as_bytes());
    hex::encode_upper(digest.get(..8).unwrap_or_default())
}

#[must_use]
pub(crate) fn normalize_replay_address_stream_id(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim().to_ascii_uppercase();
    if (8..=64).contains(&trimmed.len())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
    {
        Some(trimmed)
    } else {
        None
    }
}

// ── Command handlers ─────────────────────────────────────────────────────────

/// Handles `/schedaudit [limit] [sub=<key>]`: summary preview (up to 20 rows) + JSONL document export.
pub async fn handle_schedule_audit_command(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    command_args: &str,
) -> BotResult<()> {
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до audit-даних.").await?;
        return Ok(());
    }

    let args = match parse_schedule_audit_args(command_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            send_private_text_safe(ports, config, chat_id, &sanitize_for_telegram_html(&err))
                .await?;
            return Ok(());
        }
    };

    let db_path = config.resolved_schedules_db_path();
    let entries = ports
        .ops_store
        .load_recent_resolved_schedules(&db_path, args.limit, args.subscription_key.as_deref())
        .await?;
    if entries.is_empty() {
        send_private_text_safe(
            ports,
            config,
            chat_id,
            "Audit-таблиця порожня для вибраного фільтра.",
        )
        .await?;
        return Ok(());
    }

    let tz = config.time_zone();
    let mut summary = String::from("Resolved schedule audit (останні записи)\n");
    let _ = writeln!(summary, "Записів: {}", entries.len());
    let _ = writeln!(
        summary,
        "Фільтр sub: {}",
        sanitize_for_telegram_html(
            args.subscription_key
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(усі)")
        )
    );
    let _ = writeln!(
        summary,
        "DB: {}\n",
        sanitize_for_telegram_html(&db_path.display().to_string())
    );

    let preview_count = entries.len().min(20);
    for item in entries.iter().take(preview_count) {
        let local_ts = item
            .captured_at_utc
            .with_timezone(&tz)
            .format("%d.%m %H:%M:%S");
        let _ = writeln!(
            summary,
            "#{} {} | sub={} | {} | group={}",
            item.entry_id,
            local_ts,
            sanitize_for_telegram_html(&item.subscription_key),
            sanitize_for_telegram_html(&build_resolved_address_label(item)),
            sanitize_for_telegram_html(&item.group_key)
        );
    }
    if entries.len() > preview_count {
        let _ = writeln!(
            summary,
            "... ще {} запис(ів) в експорті.",
            entries.len() - preview_count
        );
    }

    let summary_body = truncate_diagnostic_text(summary.trim_end(), TELEGRAM_TEXT_SAFE_MAX_LEN);
    let _ = send_private_text_safe(ports, config, chat_id, &summary_body).await?;

    let jsonl = serialize_resolved_entries_jsonl(&entries);
    let ts_stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let file_name = match args
        .subscription_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        Some(sub) => format!(
            "resolved-schedules-audit-{}-{ts_stamp}.jsonl",
            sanitize_file_name_part(Some(sub), 48)
        ),
        None => format!("resolved-schedules-audit-{ts_stamp}.jsonl"),
    };

    let doc_res = ports
        .telegram
        .send_document(
            &config.bot.bot_token,
            chat_id,
            jsonl.into_bytes(),
            &file_name,
            &format!("Resolved schedule audit export ({} rows)", entries.len()),
            SendLane::Interactive,
        )
        .await?;
    if !doc_res.success {
        warn!(
            user_id,
            chat_id,
            error = doc_res.error_text.as_deref().unwrap_or("unknown"),
            "Failed to send resolved schedule audit export"
        );
    }
    Ok(())
}

/// Handles `/schedreplay`: opens interactive replay list when `command_args` is empty,
/// otherwise executes direct replay for the requested args.
pub async fn handle_schedule_replay_command(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    command_args: &str,
) -> BotResult<()> {
    let state = ctx.state;
    let ports = ctx.ports;
    let config = ctx.config;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до replay.").await?;
        return Ok(());
    }

    if command_args.trim().is_empty() {
        return render_schedule_replay_subscriptions(ctx, chat_id, user_id, 0, None, None, false)
            .await;
    }

    let args = match parse_schedule_replay_args(command_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            send_private_text_safe(ports, config, chat_id, &sanitize_for_telegram_html(&err))
                .await?;
            return Ok(());
        }
    };

    let target_chat_id =
        resolve_replay_target_chat_id(config, chat_id, args.target_chat_id.as_deref());
    let target_thread_id = resolve_replay_target_thread_id(config, args.target_thread_id);
    let db_path = config.resolved_schedules_db_path();

    let mut entries = ports
        .ops_store
        .load_recent_resolved_schedules(&db_path, args.limit, args.subscription_key.as_deref())
        .await?;

    if let Some(ref stream_id) = args.address_stream_id {
        entries.retain(|e| resolve_replay_address_stream_id(e) == *stream_id);
    }

    if entries.len() < 2 {
        send_private_text_safe(
            ports,
            config,
            chat_id,
            "Недостатньо записів для replay (потрібно мінімум 2).",
        )
        .await?;
        return Ok(());
    }

    let tz = config.time_zone();
    let subs_snapshot: HashMap<String, ChannelSubscriptionState> =
        { state.borrow().persistent.subscriptions.clone() };

    let mut buckets: BTreeMap<String, Vec<ResolvedAddressScheduleEntry>> = BTreeMap::new();
    for entry in &entries {
        buckets
            .entry(build_replay_stream_bucket_key(entry))
            .or_default()
            .push(entry.clone());
    }

    let mut change_events = Vec::new();
    let mut parse_failures = 0usize;
    for (_, mut group) in buckets {
        group.sort_by_key(|e| e.entry_id);
        if group.len() < 2 {
            continue;
        }
        let (detected, group_failures) = detect_replay_changes(&group, tz, Utc::now());
        parse_failures += group_failures;
        let events =
            build_replay_events(&detected, &subs_snapshot, &target_chat_id, target_thread_id);
        change_events.extend(events);
    }

    if change_events.is_empty() {
        send_private_text_safe(
            ports,
            config,
            chat_id,
            "Для вибраного набору записів зміни не виявлені.",
        )
        .await?;
        return Ok(());
    }

    change_events.sort_by_key(|e| e.entry_id);
    let total_formed = change_events.len();
    let was_trimmed = change_events.len() > REPLAY_MAX_MESSAGES;
    if was_trimmed {
        let skip = change_events.len() - REPLAY_MAX_MESSAGES;
        change_events = change_events.into_iter().skip(skip).collect();
    }

    let read_current = state.borrow().publication_reader();
    let send_stats = send_replay_events(
        ports,
        config,
        &change_events,
        &subs_snapshot,
        &read_current,
        ReplaySendTarget {
            admin_user_id: user_id,
            target_chat_id: &target_chat_id,
            target_thread_id,
            tz,
        },
    )
    .await;

    let mut result = String::from("Replay завершено.\n");
    let _ = writeln!(result, "Вибрано записів: {}", entries.len());
    if let Some(sub) = args.subscription_key.as_deref() {
        let _ = writeln!(result, "Фільтр sub: {}", sanitize_for_telegram_html(sub));
    }
    if let Some(addr) = args.address_stream_id.as_deref() {
        let _ = writeln!(result, "Фільтр addr: {}", sanitize_for_telegram_html(addr));
    }
    let _ = writeln!(result, "Сформовано повідомлень: {total_formed}");
    let _ = writeln!(
        result,
        "Відправлено повідомлень: {}",
        send_stats.sent_messages
    );
    let _ = writeln!(result, "Відправлено зображень: {}", send_stats.sent_images);
    let _ = writeln!(
        result,
        "Помилок відправки повідомлень: {}",
        send_stats.failed_messages
    );
    let _ = writeln!(
        result,
        "Помилок відправки зображень: {}",
        send_stats.failed_images
    );
    let _ = writeln!(result, "JSON parse помилок: {parse_failures}");
    let _ = writeln!(
        result,
        "Target chat: {}",
        sanitize_for_telegram_html(&target_chat_id)
    );
    if let Some(tid) = target_thread_id {
        let _ = writeln!(result, "Target thread: {tid}");
    }
    if was_trimmed {
        let _ = writeln!(
            result,
            "Увага: відправлено лише останні {REPLAY_MAX_MESSAGES} повідомлень."
        );
    }

    let preview_count = change_events.len().min(10);
    if preview_count > 0 {
        result.push_str("\nОстанні replay-події:\n");
        let start = change_events.len() - preview_count;
        for ev in change_events.iter().skip(start) {
            let ts = ev
                .captured_at_utc
                .with_timezone(&tz)
                .format("%d.%m %H:%M:%S");
            let _ = writeln!(
                result,
                "• {ts} | sub={} | {}",
                sanitize_for_telegram_html(&ev.subscription_key),
                sanitize_for_telegram_html(&ev.address_label)
            );
        }
    }

    let result_body = truncate_diagnostic_text(result.trim_end(), TELEGRAM_TEXT_SAFE_MAX_LEN);
    let _ = send_private_text_safe(ports, config, chat_id, &result_body).await?;
    Ok(())
}

/// Handles `/schedreplaylist` (opens the interactive replay subscription catalog).
pub async fn handle_schedule_replay_list_command(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
) -> BotResult<()> {
    render_schedule_replay_subscriptions(ctx, chat_id, user_id, 0, None, None, false).await
}

/// Renders the interactive replay catalog (`admin:rsubs:*` / `admin:rrefresh:*`, 6 items/page).
pub async fn render_schedule_replay_subscriptions(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    requested_page_index: i32,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
    force_refresh: bool,
) -> BotResult<()> {
    let state = ctx.state;
    let admin = ctx.admin;
    let ports = ctx.ports;
    let config = ctx.config;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до replay-історії.").await?;
        return Ok(());
    }

    let db_path = config.resolved_schedules_db_path();
    let db_path_str = db_path.display().to_string();
    let needs_load = {
        let adm = admin.borrow();
        force_refresh
            || adm.replay_catalog_cache.as_ref().is_none_or(|c| {
                c.db_path != db_path_str
                    || Utc::now() - c.loaded_at_utc
                        >= Duration::seconds(REPLAY_CATALOG_CACHE_TTL_SECS)
            })
    };

    if needs_load {
        if let Ok(stats) = ports.ops_store.load_resolved_address_stats(&db_path).await {
            let cache = build_replay_catalog_cache(&db_path_str, &stats);
            admin.borrow_mut().replay_catalog_cache = Some(cache);
        }
    }

    let tz = config.time_zone();
    let (body, rows) = {
        let st = state.borrow();
        let adm = admin.borrow();
        let items = build_replay_catalog_view(
            &st.persistent,
            adm.replay_catalog_cache
                .as_ref()
                .filter(|c| c.db_path == db_path_str),
        );

        let mut text = String::from("Адмінка: replay історія адрес\n");
        if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(text, "{}", sanitize_for_telegram_html(n));
        }
        let _ = writeln!(
            text,
            "\nАдрес з історією та поточних підключень: {}",
            items.len()
        );
        text.push_str("Зміни й картинки відтворюються лише після вибору адреси та періоду.\n");

        if items.is_empty() {
            text.push_str("\nПоки немає адрес для відтворення. Зміни перевіряються після вибору адреси й періоду.");
            let empty_rows = vec![
                vec![
                    InlineButton::callback("🔄 Оновити", "admin:rrefresh:0"),
                    InlineButton::callback("⬅️ До користувачів", "admin:users:0"),
                ],
                vec![InlineButton::callback("🏠 Головне меню", "admin:menu:0")],
            ];
            (
                truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN),
                empty_rows,
            )
        } else {
            let total_pages = items.len().div_ceil(REPLAY_PAGE_SIZE).max(1);
            let page_index = (requested_page_index.max(0) as usize).min(total_pages - 1);
            let start = page_index * REPLAY_PAGE_SIZE;
            let page_items = items
                .get(start..(start + REPLAY_PAGE_SIZE).min(items.len()))
                .unwrap_or_default();

            let _ = writeln!(text, "Сторінка: {}/{total_pages}", page_index + 1);
            text.push_str("Оберіть адресу і період відтворення:\n\n");

            for (offset, item) in page_items.iter().enumerate() {
                let index = start + offset + 1;
                let _ = writeln!(
                    text,
                    "{index}. {}",
                    sanitize_for_telegram_html(&item.address_label)
                );
                let _ = writeln!(
                    text,
                    "   sub: {}",
                    sanitize_for_telegram_html(&item.subscription_key)
                );
                if item.entry_count > 0 {
                    let first = item
                        .first_captured_at_utc
                        .map(|t| t.with_timezone(&tz).format("%d.%m.%Y %H:%M").to_string())
                        .unwrap_or_else(|| "—".to_string());
                    let last = item
                        .last_captured_at_utc
                        .map(|t| t.with_timezone(&tz).format("%d.%m.%Y %H:%M").to_string())
                        .unwrap_or_else(|| "—".to_string());
                    let _ = writeln!(
                        text,
                        "   записів: {}; період: {first} - {last}",
                        item.entry_count
                    );
                } else {
                    text.push_str("   Історію перевіримо після вибору періоду.\n");
                }
            }

            let mut rows = Vec::new();
            for item in page_items {
                let run_action = if item.resolve_raw_alias { "rc" } else { "rrun" };
                let json_action = if item.resolve_raw_alias {
                    "rjc"
                } else {
                    "rjson"
                };
                let compact_sub = compact_manage_selector(&item.subscription_key);
                rows.push(vec![InlineButton::callback(
                    build_replay_subscription_button_text(item),
                    "admin:noop:replay_item",
                )]);
                rows.push(vec![
                    InlineButton::callback(
                        "🔁 1 день",
                        format!(
                            "admin:{run_action}:{compact_sub}|{}|{}|{page_index}",
                            item.address_stream_id,
                            ReplayWindow::LastDay.token()
                        ),
                    ),
                    InlineButton::callback(
                        "🔁 2 дні",
                        format!(
                            "admin:{run_action}:{compact_sub}|{}|{}|{page_index}",
                            item.address_stream_id,
                            ReplayWindow::LastTwoDays.token()
                        ),
                    ),
                    InlineButton::callback(
                        "🔁 Весь час",
                        format!(
                            "admin:{run_action}:{compact_sub}|{}|{}|{page_index}",
                            item.address_stream_id,
                            ReplayWindow::AllTime.token()
                        ),
                    ),
                ]);
                rows.push(vec![InlineButton::callback(
                    "📄 Отримати JSON",
                    format!(
                        "admin:{json_action}:{compact_sub}|{}|{page_index}",
                        item.address_stream_id
                    ),
                )]);
            }

            if total_pages > 1 {
                let mut nav = Vec::new();
                if page_index > 0 {
                    nav.push(InlineButton::callback(
                        "⬅️",
                        format!("admin:rsubs:{}", page_index - 1),
                    ));
                }
                nav.push(InlineButton::callback(
                    format!("{}/{total_pages}", page_index + 1),
                    "admin:noop:replay_list",
                ));
                if page_index + 1 < total_pages {
                    nav.push(InlineButton::callback(
                        "➡️",
                        format!("admin:rsubs:{}", page_index + 1),
                    ));
                }
                rows.push(nav);
            }

            rows.push(vec![
                InlineButton::callback("🔄 Оновити", format!("admin:rrefresh:{page_index}")),
                InlineButton::callback("⬅️ До користувачів", "admin:users:0"),
            ]);
            rows.push(vec![InlineButton::callback(
                "🏠 Головне меню",
                "admin:menu:0",
            )]);

            (
                truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN),
                rows,
            )
        }
    };

    let _ =
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows).await?;
    Ok(())
}

fn resolve_compact_replay_subscription_key(
    ctx: crate::admin::AdminContext<'_>,
    raw_key: &str,
) -> String {
    let trimmed = raw_key.trim();
    if !trimmed.starts_with('~') {
        return trimmed.to_string();
    }
    if let Some(found) = ctx
        .state
        .borrow()
        .persistent
        .subscriptions
        .keys()
        .find(|k| compact_manage_selector(k) == trimmed)
    {
        return found.clone();
    }
    if let Some(found) = ctx
        .admin
        .borrow()
        .replay_catalog_cache
        .as_ref()
        .and_then(|c| {
            c.items
                .iter()
                .find(|item| compact_manage_selector(&item.subscription_key) == trimmed)
                .map(|item| item.subscription_key.clone())
        })
    {
        return found;
    }
    trimmed.to_string()
}

async fn resolve_replay_subscription_key_async(
    ports: &BotPorts,
    db_path: &std::path::Path,
    subs_snapshot: Option<&HashMap<String, ChannelSubscriptionState>>,
    raw_key: &str,
) -> String {
    let trimmed = raw_key.trim();
    if !trimmed.starts_with('~') {
        return trimmed.to_string();
    }
    if let Some(subs) = subs_snapshot {
        if let Some(found) = subs.keys().find(|k| compact_manage_selector(k) == trimmed) {
            return found.clone();
        }
    }
    if let Ok(stats) = ports.ops_store.load_resolved_address_stats(db_path).await {
        if let Some(found) = stats
            .iter()
            .map(|s| s.subscription_key.trim())
            .find(|k| !k.is_empty() && compact_manage_selector(k) == trimmed)
        {
            return found.to_string();
        }
    }
    if let Ok(stats) = ports
        .ops_store
        .load_resolved_subscription_stats(db_path)
        .await
    {
        if let Some(found) = stats
            .iter()
            .map(|s| s.subscription_key.trim())
            .find(|k| !k.is_empty() && compact_manage_selector(k) == trimmed)
        {
            return found.to_string();
        }
    }
    trimmed.to_string()
}

/// Spawns a deduplicated background replay window job (`admin:rrun:*` / `admin:rc:*`).
pub(crate) fn queue_replay_window_job(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    payload: &ReplayRunPayload,
    resolve_raw_alias: bool,
) -> bool {
    let sub_key = resolve_compact_replay_subscription_key(ctx, &payload.subscription_key);
    let key = format!(
        "replay:{}:{}",
        sub_key.to_ascii_uppercase(),
        payload.window.token()
    );
    let Some(guard) = ctx.admin.borrow().try_acquire_job_key(&key) else {
        return false;
    };
    let subs_snapshot = ctx.state.borrow().persistent.subscriptions.clone();
    let read_current = ctx.state.borrow().publication_reader();
    let bg_ports = ctx.ports.clone();
    let bg_config = ctx.config.clone();
    let addr = payload.address_stream_id.clone();
    let window = payload.window;

    let handle = tokio::spawn(async move {
        let _guard = guard;
        let summary = replay_schedule_window_checked(
            &bg_ports,
            &bg_config,
            &subs_snapshot,
            &read_current,
            ReplayWindowRequest {
                admin_user_id: user_id,
                subscription_key: &sub_key,
                address_stream_id: addr.as_deref(),
                window,
                fallback_chat_id: chat_id,
                resolve_raw_alias,
            },
        )
        .await;
        if bg_config.is_admin(user_id) {
            let _ = send_private_text_safe(&bg_ports, &bg_config, chat_id, &summary).await;
        }
    });
    ctx.admin.borrow_mut().push_background_job(handle);
    true
}

/// Spawns a deduplicated background JSONL export job (`admin:rjson:*` / `admin:rjc:*`).
pub(crate) fn queue_replay_json_export_job(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    payload: &ReplayJsonPayload,
    resolve_raw_alias: bool,
) -> bool {
    let sub_key = resolve_compact_replay_subscription_key(ctx, &payload.subscription_key);
    let key = format!("export:{user_id}:{}", sub_key.to_ascii_uppercase());
    let Some(guard) = ctx.admin.borrow().try_acquire_job_key(&key) else {
        return false;
    };
    let bg_ports = ctx.ports.clone();
    let bg_config = ctx.config.clone();
    let addr = payload.address_stream_id.clone();

    let handle = tokio::spawn(async move {
        let _guard = guard;
        let summary = export_replay_subscription_json(
            &bg_ports,
            &bg_config,
            chat_id,
            &sub_key,
            addr.as_deref(),
            resolve_raw_alias,
        )
        .await;
        if bg_config.is_admin(user_id) {
            let _ = send_private_text_safe(&bg_ports, &bg_config, chat_id, &summary).await;
        }
    });
    ctx.admin.borrow_mut().push_background_job(handle);
    true
}

/// Runs a replay over a `ReplayWindow` for a subscription/address stream and returns a summary report.
pub async fn replay_schedule_window(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    subs_snapshot: &HashMap<String, ChannelSubscriptionState>,
    req: ReplayWindowRequest<'_>,
) -> String {
    replay_schedule_window_checked(
        ports,
        config,
        subs_snapshot,
        &|key| subs_snapshot.get(key).cloned(),
        req,
    )
    .await
}

type PublicationReader<'a> = dyn Fn(&str) -> Option<ChannelSubscriptionState> + Send + Sync + 'a;

async fn replay_schedule_window_checked(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    subs_snapshot: &HashMap<String, ChannelSubscriptionState>,
    read_current: &PublicationReader<'_>,
    req: ReplayWindowRequest<'_>,
) -> String {
    let ReplayWindowRequest {
        admin_user_id,
        subscription_key,
        address_stream_id,
        window,
        fallback_chat_id,
        resolve_raw_alias,
    } = req;
    let db_path = config.resolved_schedules_db_path();
    let resolved_sub =
        resolve_replay_subscription_key_async(ports, &db_path, Some(subs_snapshot), subscription_key)
            .await;
    let safe_sub = sanitize_for_telegram_html(&resolved_sub);
    let captured_from = match window {
        ReplayWindow::LastDay => Some(Utc::now() - Duration::days(1)),
        ReplayWindow::LastTwoDays => Some(Utc::now() - Duration::days(2)),
        ReplayWindow::AllTime => None,
    };

    let Ok(mut entries) = ports
        .ops_store
        .load_recent_resolved_schedules(&db_path, REPLAY_MAX_LIMIT, Some(&resolved_sub))
        .await
    else {
        return format!("Replay не виконано: помилка читання історії для {safe_sub}.");
    };

    if let Some(cutoff) = captured_from {
        entries.retain(|e| e.captured_at_utc >= cutoff);
    }
    let normalized_stream = normalize_replay_address_stream_id(address_stream_id);
    if let Some(ref stream_id) = normalized_stream {
        entries = filter_replay_selection(&entries, stream_id, resolve_raw_alias);
    }

    if entries.len() < 2 {
        return format!(
            "Replay не виконано: для {safe_sub} недостатньо записів у періоді {}.",
            window.label()
        );
    }

    let tz = config.time_zone();
    let (detected_changes, parse_failures) = detect_replay_changes(&entries, tz, Utc::now());
    if detected_changes.is_empty() {
        return format!(
            "Replay не виконано: у періоді {} для {safe_sub} змін не знайдено.",
            window.label()
        );
    }

    let target_chat_id = resolve_replay_target_chat_id(config, fallback_chat_id, None);
    let target_thread_id = resolve_replay_target_thread_id(config, None);
    let mut replay_events = build_replay_events(
        &detected_changes,
        subs_snapshot,
        &target_chat_id,
        target_thread_id,
    );
    if replay_events.is_empty() {
        return format!("Replay не виконано: для {safe_sub} не вдалося сформувати події змін.");
    }

    replay_events.sort_by_key(|e| e.entry_id);
    let total_formed = replay_events.len();
    let was_trimmed = replay_events.len() > REPLAY_MAX_MESSAGES;
    if was_trimmed {
        let skip = replay_events.len() - REPLAY_MAX_MESSAGES;
        replay_events = replay_events.into_iter().skip(skip).collect();
    }

    let send_stats = send_replay_events(
        ports,
        config,
        &replay_events,
        subs_snapshot,
        read_current,
        ReplaySendTarget {
            admin_user_id,
            target_chat_id: &target_chat_id,
            target_thread_id,
            tz,
        },
    )
    .await;

    let mut summary = String::new();
    let _ = writeln!(
        summary,
        "Replay {} для {safe_sub} завершено.",
        window.label()
    );
    if let Some(addr) = normalized_stream.as_deref() {
        let _ = writeln!(summary, "Фільтр addr: {}", sanitize_for_telegram_html(addr));
    }
    let _ = writeln!(summary, "Вибрано записів: {}", entries.len());
    let _ = writeln!(summary, "Виявлено змін: {}", detected_changes.len());
    let _ = writeln!(summary, "Сформовано повідомлень: {total_formed}");
    let _ = writeln!(
        summary,
        "Відправлено повідомлень: {}",
        send_stats.sent_messages
    );
    let _ = writeln!(summary, "Відправлено зображень: {}", send_stats.sent_images);
    let _ = writeln!(
        summary,
        "Помилок відправки повідомлень: {}",
        send_stats.failed_messages
    );
    let _ = writeln!(
        summary,
        "Помилок відправки зображень: {}",
        send_stats.failed_images
    );
    let _ = writeln!(summary, "JSON parse помилок: {parse_failures}");
    let _ = writeln!(
        summary,
        "Target chat: {}",
        sanitize_for_telegram_html(&target_chat_id)
    );
    if let Some(tid) = target_thread_id {
        let _ = writeln!(summary, "Target thread: {tid}");
    }
    if was_trimmed {
        let _ = writeln!(
            summary,
            "Увага: відправлено лише останні {REPLAY_MAX_MESSAGES} повідомлень."
        );
    }
    truncate_diagnostic_text(summary.trim_end(), TELEGRAM_TEXT_SAFE_MAX_LEN)
}

/// Exports resolved schedule history for one subscription/address stream as a `.jsonl` document.
pub async fn export_replay_subscription_json(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    target_chat_id: i64,
    subscription_key: &str,
    address_stream_id: Option<&str>,
    resolve_raw_alias: bool,
) -> String {
    let trimmed_input = subscription_key.trim();
    if trimmed_input.is_empty() {
        return "JSON-експорт не виконано: не вказано subscription key.".to_string();
    }

    let db_path = config.resolved_schedules_db_path();
    let resolved_sub = resolve_replay_subscription_key_async(ports, &db_path, None, trimmed_input).await;
    let normalized_sub = resolved_sub.as_str();
    let safe_sub = sanitize_for_telegram_html(normalized_sub);
    let Ok(mut entries) = ports
        .ops_store
        .load_recent_resolved_schedules(&db_path, REPLAY_MAX_LIMIT, Some(normalized_sub))
        .await
    else {
        return format!("JSON-експорт не виконано: помилка читання бази для {safe_sub}.");
    };

    let normalized_stream = normalize_replay_address_stream_id(address_stream_id);
    if let Some(ref stream_id) = normalized_stream {
        entries = filter_replay_selection(&entries, stream_id, resolve_raw_alias);
    }
    if entries.is_empty() {
        return format!("JSON-експорт не виконано: для {safe_sub} записи не знайдено.");
    }

    let jsonl = serialize_resolved_entries_jsonl(&entries);
    let file_name = format!(
        "resolved-schedules-{}-{}.jsonl",
        sanitize_file_name_part(Some(normalized_sub), 48),
        Utc::now().format("%Y%m%d-%H%M%S")
    );
    let caption = format!(
        "Replay JSON export ({} rows) for {}",
        entries.len(),
        sanitize_for_telegram_html(normalized_sub)
    );

    match ports
        .telegram
        .send_document(
            &config.bot.bot_token,
            target_chat_id,
            jsonl.into_bytes(),
            &file_name,
            &caption,
            SendLane::Background,
        )
        .await
    {
        Ok(res) if res.success => match normalized_stream {
            Some(addr) => format!(
                "JSON відправлено: {} запис(ів) для {safe_sub} (addr={}).",
                entries.len(),
                sanitize_for_telegram_html(&addr)
            ),
            None => format!(
                "JSON відправлено: {} запис(ів) для {safe_sub}.",
                entries.len()
            ),
        },
        Ok(res) => format!(
            "Не вдалося надіслати JSON для {safe_sub}: {}",
            diagnostic_text(Some(res.error_text.as_deref().unwrap_or("невідома помилка")), 200)
        ),
        Err(err) => format!(
            "Не вдалося надіслати JSON для {safe_sub}: {}",
            diagnostic_text(Some(&err.to_string()), 200)
        ),
    }
}

/// Handles `/schedbackfill_cancel [days=N|hours=N] [sub=ID] [dry=1]`.
pub async fn handle_schedule_backfill_cancel_command(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    command_args: &str,
) -> BotResult<()> {
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до backfill.").await?;
        return Ok(());
    }

    let args = match parse_schedule_backfill_cancel_args(command_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            send_private_text_safe(ports, config, chat_id, &sanitize_for_telegram_html(&err))
                .await?;
            return Ok(());
        }
    };

    let db_path = config.resolved_schedules_db_path();
    let tz = config.time_zone();
    let now_utc = Utc::now();
    let captured_from_utc = now_utc - args.lookback_window;

    let subscription_keys: Vec<String> = if let Some(ref sub) = args.subscription_key {
        vec![sub.clone()]
    } else {
        let stats = ports
            .ops_store
            .load_resolved_subscription_stats(&db_path)
            .await?;
        let mut keys: Vec<String> = stats
            .into_iter()
            .filter(|s| {
                s.entry_count >= 2
                    && !s.subscription_key.trim().is_empty()
                    && s.last_captured_at_utc >= captured_from_utc
            })
            .map(|s| s.subscription_key.trim().to_string())
            .collect();
        keys.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        keys.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        keys
    };

    if subscription_keys.is_empty() {
        send_private_text_safe(
            ports,
            config,
            chat_id,
            "Немає підписок для backfill у вибраному періоді.",
        )
        .await?;
        return Ok(());
    }

    let (subs_snapshot, active_count_by_chat) = {
        let st = state.borrow();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for sub in st.persistent.subscriptions.values() {
            if sub.enabled && !sub.channel_chat_id.trim().is_empty() {
                *counts
                    .entry(sub.channel_chat_id.trim().to_ascii_lowercase())
                    .or_insert(0) += 1;
            }
        }
        (st.persistent.subscriptions.clone(), counts)
    };

    let mut scanned = 0usize;
    let mut detected = 0usize;
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut dry_candidates = 0usize;
    let mut skipped_not_in_state = 0usize;
    let mut skipped_disabled = 0usize;
    let mut skipped_notify_off = 0usize;
    let mut skipped_no_cancellation = 0usize;
    let mut parse_failures = 0usize;
    let mut preview: Vec<String> = Vec::new();

    for key in &subscription_keys {
        scanned += 1;
        let Some(sub) = subs_snapshot.get(key) else {
            skipped_not_in_state += 1;
            continue;
        };
        if !sub.enabled {
            skipped_disabled += 1;
            continue;
        }
        if !sub.notify_on_schedule_changes {
            skipped_notify_off += 1;
            continue;
        }

        let entries = ports
            .ops_store
            .load_recent_resolved_schedules(&db_path, REPLAY_MAX_LIMIT, Some(key))
            .await?;
        let (found_cancel, sub_failures) =
            try_find_latest_schedule_cancellation_change(&entries, captured_from_utc, tz, now_utc);
        parse_failures += sub_failures;

        let Some((event_captured_at_utc, cancel_text)) = found_cancel else {
            skipped_no_cancellation += 1;
            continue;
        };
        detected += 1;

        // The owner may have hidden the address or changed the chat during the history read.
        let Some(current) = state.borrow().persistent.subscriptions.get(key).cloned() else {
            skipped_not_in_state += 1;
            continue;
        };
        if !current.enabled || interactive_sync_target(&current) != interactive_sync_target(sub) {
            skipped_disabled += 1;
            continue;
        }
        if !current.notify_on_schedule_changes {
            skipped_notify_off += 1;
            continue;
        }
        let sub = &current;
        let include_addr = active_count_by_chat
            .get(&sub.channel_chat_id.trim().to_ascii_lowercase())
            .is_some_and(|&c| c > 1);
        let event_local = event_captured_at_utc
            .with_timezone(&tz)
            .format("%d.%m.%Y %H:%M:%S")
            .to_string();
        let body = format!(
            "{}\n🕒 Подія зафіксована: {event_local}",
            attach_address_to_schedule_notification(
                &cancel_text,
                &public_address_label(sub),
                include_addr
            )
        );

        if args.dry_run {
            dry_candidates += 1;
            if preview.len() < 20 {
                preview.push(format!(
                    "• {} | {} | {event_local}",
                    sanitize_for_telegram_html(&sub.subscription_id),
                    sanitize_for_telegram_html(&sub.address_label)
                ));
            }
            continue;
        }

        let read_current = state.borrow().publication_reader();
        match ports
            .telegram
            .send_publication_text(
                &config.bot.bot_token,
                SendTextRequest {
                    chat_id: sub.channel_chat_id.clone(),
                    text: body,
                    lane: SendLane::Background,
                    message_thread_id: sub.message_thread_id,
                    ..SendTextRequest::default()
                },
                &|| {
                    config.is_admin(user_id)
                        && read_current(key).is_some_and(|live| {
                            live.enabled
                                && live.notify_on_schedule_changes
                                && interactive_sync_target(&live) == interactive_sync_target(sub)
                                && public_address_label(&live) == public_address_label(sub)
                        })
                },
            )
            .await
        {
            Ok(send_res) if send_res.success => {
                sent += 1;
                if preview.len() < 20 {
                    preview.push(format!(
                        "✅ {} | {} | {event_local}",
                        sanitize_for_telegram_html(&sub.subscription_id),
                        sanitize_for_telegram_html(&sub.address_label)
                    ));
                }
            }
            Ok(send_res) => {
                failed += 1;
                if preview.len() < 20 {
                    preview.push(format!(
                        "❌ {} | {} | помилка: {}",
                        sanitize_for_telegram_html(&sub.subscription_id),
                        sanitize_for_telegram_html(&sub.address_label),
                        diagnostic_text(
                            Some(send_res.error_text.as_deref().unwrap_or("невідома")),
                            120
                        )
                    ));
                }
            }
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                failed += 1;
                warn!(
                    subscription_id = %sub.subscription_id,
                    error = %err,
                    "Schedule backfill cancellation transport error"
                );
                if preview.len() < 20 {
                    preview.push(format!(
                        "❌ {} | {} | помилка: {}",
                        sanitize_for_telegram_html(&sub.subscription_id),
                        sanitize_for_telegram_html(&sub.address_label),
                        diagnostic_text(Some(&err.to_string()), 120)
                    ));
                }
            }
        }
    }

    let mut report = String::from("Backfill скасованих погодинних відключень завершено.\n");
    let _ = writeln!(
        report,
        "Режим: {}",
        if args.dry_run {
            "dry-run (без відправки)"
        } else {
            "відправка"
        }
    );
    let _ = writeln!(report, "Період: останні {}", args.lookback_label);
    let _ = writeln!(
        report,
        "Фільтр sub: {}",
        sanitize_for_telegram_html(args.subscription_key.as_deref().unwrap_or("(усі)"))
    );
    let _ = writeln!(report, "Перевірено підписок: {scanned}");
    let _ = writeln!(report, "Знайдено подій скасування: {detected}");
    if args.dry_run {
        let _ = writeln!(report, "Кандидатів до відправки: {dry_candidates}");
    } else {
        let _ = writeln!(report, "Відправлено: {sent}");
        let _ = writeln!(report, "Помилок відправки: {failed}");
    }
    let _ = writeln!(
        report,
        "Пропущено: немає у state={skipped_not_in_state}, вимкнено={skipped_disabled}, notifySchedule=OFF={skipped_notify_off}, без скасувань={skipped_no_cancellation}."
    );
    if parse_failures > 0 {
        let _ = writeln!(report, "JSON parse помилок: {parse_failures}");
    }
    if !preview.is_empty() {
        let _ = writeln!(
            report,
            "\n{}",
            if args.dry_run {
                "Кандидати (перші 20):"
            } else {
                "Результати (перші 20):"
            }
        );
        for line in preview {
            let _ = writeln!(report, "{line}");
        }
    }

    let report_body = truncate_diagnostic_text(report.trim_end(), TELEGRAM_TEXT_SAFE_MAX_LEN);
    let _ = send_private_text_safe(ports, config, chat_id, &report_body).await?;
    Ok(())
}

// ── Replay change detection, event generation & rendering ────────────────────

/// Detects group, meaningful schedule slot, and outage-info changes across ordered audit entries.
#[must_use]
pub fn detect_replay_changes(
    entries: &[ResolvedAddressScheduleEntry],
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> (Vec<ReplayDetectedChange>, usize) {
    let _ = now_utc;
    if entries.len() < 2 {
        return (Vec::new(), 0);
    }

    let mut ordered: Vec<&ResolvedAddressScheduleEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.entry_id);

    let mut parse_failures = 0usize;
    let mut changes = Vec::new();

    for pair in ordered.windows(2) {
        let [previous, current] = pair else {
            continue;
        };

        let prev_snap = try_parse_replay_snapshot(previous);
        let curr_snap = try_parse_replay_snapshot(current);
        if (prev_snap.is_none() && !previous.schedule_json.trim().is_empty())
            || (curr_snap.is_none() && !current.schedule_json.trim().is_empty())
        {
            parse_failures += 1;
        }

        let mut group_changed = false;
        let mut meaningful_details = Vec::new();
        let mut prev_group = String::new();
        let mut curr_group = String::new();

        if let (Some(ps), Some(cs)) = (prev_snap, curr_snap) {
            prev_group = ps.group_key.clone();
            curr_group = cs.group_key.clone();
            group_changed = !prev_group.eq_ignore_ascii_case(&curr_group);
            let raw_details =
                build_replay_schedule_change_details(&ps, &cs, tz, current.captured_at_utc);
            meaningful_details = filter_meaningful_schedule_change_details(
                &raw_details,
                current.captured_at_utc,
                tz,
            );
        }

        let prev_outage = normalize_outage_info_text(previous.outage_info.as_deref());
        let curr_outage = normalize_outage_info_text(current.outage_info.as_deref());
        let prev_key = resolve_replay_outage_key(previous, prev_outage.as_deref(), true);
        let curr_key = resolve_replay_outage_key(current, curr_outage.as_deref(), false);
        let outage_changed = has_outage_info_changed(
            prev_key.as_deref(),
            curr_key.as_deref(),
            prev_outage.as_deref(),
            curr_outage.as_deref(),
        );

        if !group_changed && meaningful_details.is_empty() && !outage_changed {
            continue;
        }

        changes.push(ReplayDetectedChange {
            entry_id: current.entry_id,
            captured_at_utc: current.captured_at_utc,
            subscription_key: current.subscription_key.clone(),
            address_label: build_resolved_address_label(current),
            previous_group_key: prev_group,
            current_group_key: curr_group,
            group_changed,
            schedule_change_details: meaningful_details,
            outage_info_changed: outage_changed,
            previous_outage_info: prev_outage,
            current_outage_info: curr_outage,
            current_schedule_json: current.schedule_json.clone(),
        });
    }

    (changes, parse_failures)
}

fn build_replay_events(
    detected: &[ReplayDetectedChange],
    subs_snapshot: &HashMap<String, ChannelSubscriptionState>,
    target_chat_id: &str,
    target_thread_id: Option<i32>,
) -> Vec<ReplayScheduleChangeEvent> {
    let mut events = Vec::new();
    for change in detected {
        let sub_key = if change.subscription_key.trim().is_empty() {
            "<unknown>".to_string()
        } else {
            change.subscription_key.trim().to_string()
        };
        // A historical address is never consent to publish it. Visibility applies only
        // to the subscription's own chat and topic, including for administrative replays.
        let address_label = subs_snapshot
            .get(&sub_key)
            .filter(|sub| {
                sub.enabled
                    && sub.channel_chat_id == target_chat_id
                    && sub.message_thread_id == target_thread_id
            })
            .map(public_address_label)
            .unwrap_or_default();

        if change.group_changed || !change.schedule_change_details.is_empty() {
            if let Some(img_data) = build_replay_image_render_data(change) {
                events.push(ReplayScheduleChangeEvent {
                    entry_id: change.entry_id,
                    captured_at_utc: change.captured_at_utc,
                    subscription_key: sub_key.clone(),
                    address_label: address_label.clone(),
                    message: String::new(),
                    image_render_data: Some(img_data),
                });
            }
        }

        if change.outage_info_changed {
            let notify_outage = subs_snapshot
                .get(&sub_key)
                .is_some_and(|s| s.notify_on_outage_info_changes);
            if notify_outage {
                let msg = build_outage_info_change_notification(
                    &address_label,
                    !address_label.is_empty(),
                    change.previous_outage_info.as_deref(),
                    change.current_outage_info.as_deref(),
                );
                if !msg.trim().is_empty() {
                    events.push(ReplayScheduleChangeEvent {
                        entry_id: change.entry_id,
                        captured_at_utc: change.captured_at_utc,
                        subscription_key: sub_key,
                        address_label,
                        message: msg,
                        image_render_data: None,
                    });
                }
            }
        }
    }
    events
}

struct ReplaySendTarget<'a> {
    admin_user_id: i64,
    target_chat_id: &'a str,
    target_thread_id: Option<i32>,
    tz: Tz,
}

async fn send_replay_events(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    events: &[ReplayScheduleChangeEvent],
    subs_snapshot: &HashMap<String, ChannelSubscriptionState>,
    read_current: &PublicationReader<'_>,
    target: ReplaySendTarget<'_>,
) -> ReplaySendStats {
    let ReplaySendTarget {
        admin_user_id,
        target_chat_id,
        target_thread_id,
        tz,
    } = target;
    let mut stats = ReplaySendStats::default();
    let base_dir = config.resolved_data_dir();

    for ev in events {
        if !config.is_admin(admin_user_id) {
            break;
        }

        let can_replay = || {
            if !config.is_admin(admin_user_id) {
                return false;
            }
            let Some(previous) = subs_snapshot.get(&ev.subscription_key) else {
                return ev.address_label.is_empty();
            };
            read_current(&ev.subscription_key).is_some_and(|live| {
                live.enabled
                    && interactive_sync_target(&live) == interactive_sync_target(previous)
                    && live.post_appearance_settings == previous.post_appearance_settings
                    && public_address_label(&live) == public_address_label(previous)
                    && (ev.message.is_empty() || live.notify_on_outage_info_changes)
            })
        };
        if let Some(ref img) = ev.image_render_data {
            if let Ok(schedule_doc) = serde_json::from_str::<Value>(&img.schedule_json) {
                let sub_opt = subs_snapshot.get(&ev.subscription_key).filter(|sub| {
                    sub.enabled
                        && sub.channel_chat_id == target_chat_id
                        && sub.message_thread_id == target_thread_id
                });
                let appearance = PostAppearanceSettings {
                    show_address_line: !ev.address_label.is_empty(),
                    ..PostAppearanceSettings::default()
                };
                let mut epochs: Vec<i64> =
                    img.day_epochs.iter().copied().filter(|&e| e > 0).collect();
                epochs.sort_unstable();
                epochs.dedup();

                for day_epoch in epochs {
                    if !config.is_admin(admin_user_id) {
                        break;
                    }
                    let day_label = resolve_publish_day_label(day_epoch, tz, ev.captured_at_utc);
                    let caption_build = ScheduleCaptionBuilder::build(
                        &schedule_doc,
                        &img.group_key,
                        day_epoch,
                        day_label,
                        &ev.address_label,
                        Some(&img.group_label),
                        None,
                        tz,
                        Some(&appearance),
                    );
                    if !caption_build.has_schedule_data {
                        continue;
                    }
                    if config.bot.skip_publish_when_no_outages
                        && !caption_build.has_scheduled_outages
                    {
                        continue;
                    }

                    let Ok(png_bytes) = ports
                        .renderer
                        .render_personal(
                            &img.schedule_json,
                            &img.group_key,
                            day_epoch,
                            &ev.address_label,
                            sub_opt,
                            None,
                            &config.bot,
                            &base_dir,
                        )
                        .await
                    else {
                        stats.failed_images += 1;
                        continue;
                    };

                    let bannered =
                        prepend_schedule_update_banner(&caption_build.caption, day_label, true);
                    let caption =
                        append_replay_event_timestamp_to_caption(&bannered, ev.captured_at_utc, tz);
                    let file_name = build_png_file_name(&img.group_key, day_epoch);

                    match ports
                        .telegram
                        .send_publication_photo(
                            &config.bot.bot_token,
                            SendPhotoRequest {
                                chat_id: target_chat_id.to_string(),
                                png_bytes,
                                file_name,
                                caption,
                                lane: SendLane::Background,
                                message_thread_id: target_thread_id,
                                disable_notification: false,
                                reply_to_message_id: None,
                            },
                            &can_replay,
                        )
                        .await
                    {
                        Ok(res) if res.success => stats.sent_images += 1,
                        _ => stats.failed_images += 1,
                    }
                }
            } else {
                stats.failed_images += 1;
            }
        }

        if ev.message.trim().is_empty() {
            continue;
        }
        if !config.is_admin(admin_user_id) {
            break;
        }
        let msg = append_replay_event_timestamp(&ev.message, ev.captured_at_utc, tz);
        match ports
            .telegram
            .send_publication_text(
                &config.bot.bot_token,
                SendTextRequest {
                    chat_id: target_chat_id.to_string(),
                    text: msg,
                    lane: SendLane::Background,
                    message_thread_id: target_thread_id,
                    ..SendTextRequest::default()
                },
                &can_replay,
            )
            .await
        {
            Ok(res) if res.success => stats.sent_messages += 1,
            _ => stats.failed_messages += 1,
        }
    }

    stats
}

// ── Internal helpers ─────────────────────────────────────────────────────────

struct ReplayScheduleSnapshot {
    group_key: String,
    day_summary_by_epoch: BTreeMap<i64, String>,
}

struct ReplayTimeZoneSlot {
    slot_key: String,
    start_minutes: i32,
    end_minutes: i32,
}

fn try_parse_replay_snapshot(
    entry: &ResolvedAddressScheduleEntry,
) -> Option<ReplayScheduleSnapshot> {
    if entry.schedule_json.trim().is_empty() {
        return None;
    }
    let root: Value = serde_json::from_str(&entry.schedule_json).ok()?;
    let day_schedules = root.get("daySchedules")?.as_object()?;
    let group_key = root
        .get("groupKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(entry.group_key.trim())
        .to_string();
    let slots = resolve_replay_time_zone_slots(&root);

    let mut day_summary_by_epoch = BTreeMap::new();
    for (k, v) in day_schedules {
        let Ok(epoch) = k.parse::<i64>() else {
            continue;
        };
        if v.is_object() {
            day_summary_by_epoch.insert(epoch, build_replay_schedule_slots_summary(v, &slots));
        }
    }
    if day_summary_by_epoch.is_empty() {
        return None;
    }

    Some(ReplayScheduleSnapshot {
        group_key,
        day_summary_by_epoch,
    })
}

fn resolve_replay_time_zone_slots(root: &Value) -> Vec<ReplayTimeZoneSlot> {
    let Some(tz_obj) = root.get("timeZoneSlots").and_then(Value::as_object) else {
        return (0..24)
            .map(|h| ReplayTimeZoneSlot {
                slot_key: (h + 1).to_string(),
                start_minutes: h * 60,
                end_minutes: (h + 1) * 60,
            })
            .collect();
    };

    let mut ordered: Vec<(i32, String, String)> = tz_obj
        .iter()
        .map(|(k, v)| {
            let idx = k.parse::<i32>().unwrap_or(0);
            let label = v
                .as_array()
                .and_then(|arr| arr.get(1).or_else(|| arr.first()))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (idx, k.clone(), label)
        })
        .collect();
    ordered.sort_by_key(|(idx, _, _)| *idx);

    let mut slots = Vec::with_capacity(ordered.len());
    for (i, (_, slot_key, label)) in ordered.iter().enumerate() {
        let start = parse_replay_start_minutes(label).unwrap_or((i as i32) * 60);
        let mut end = if let Some((_, _, next_label)) = ordered.get(i + 1) {
            parse_replay_start_minutes(next_label).unwrap_or(((i + 1) as i32) * 60)
        } else {
            24 * 60
        };
        if end <= start {
            end = start + 60;
        }
        slots.push(ReplayTimeZoneSlot {
            slot_key: slot_key.clone(),
            start_minutes: start,
            end_minutes: end.min(24 * 60),
        });
    }
    slots
}

fn parse_replay_start_minutes(value: &str) -> Option<i32> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((h_str, m_str)) = trimmed.split_once(':') {
        let h = h_str.trim().parse::<i32>().ok()?;
        let m = m_str
            .trim()
            .get(..2)
            .unwrap_or(m_str.trim())
            .parse::<i32>()
            .ok()?;
        return Some(h.clamp(0, 24) * 60 + m.clamp(0, 59));
    }
    if let Some((start_str, _)) = trimmed.split_once('-') {
        let h = start_str.trim().parse::<i32>().ok()?;
        return Some(h.clamp(0, 24) * 60);
    }
    let h = trimmed.parse::<i32>().ok()?;
    Some(h.clamp(0, 24) * 60)
}

fn build_replay_schedule_slots_summary(day_node: &Value, slots: &[ReplayTimeZoneSlot]) -> String {
    let mut has_any = false;
    let mut mandatory = Vec::new();
    let mut probable = Vec::new();

    for slot in slots {
        let raw = day_node.get(&slot.slot_key).and_then(Value::as_str);
        if raw.is_some_and(|s| !s.trim().is_empty()) {
            has_any = true;
        }
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("no") => mandatory.push((slot.start_minutes, slot.end_minutes)),
            Some("first") => mandatory.push((
                slot.start_minutes,
                (slot.start_minutes + 30).min(slot.end_minutes),
            )),
            Some("second") => mandatory.push((
                (slot.start_minutes + 30).min(slot.end_minutes),
                slot.end_minutes,
            )),
            Some("maybe") => probable.push((slot.start_minutes, slot.end_minutes)),
            Some("mfirst") => probable.push((
                slot.start_minutes,
                (slot.start_minutes + 30).min(slot.end_minutes),
            )),
            Some("msecond") => probable.push((
                (slot.start_minutes + 30).min(slot.end_minutes),
                slot.end_minutes,
            )),
            _ => {}
        }
    }

    if !has_any {
        return "дані графіка недоступні".to_string();
    }

    let merged_mandatory = merge_minute_chunks(mandatory);
    let merged_probable = merge_minute_chunks(probable);
    let mut parts = Vec::new();
    if !merged_mandatory.is_empty() {
        parts.push(format!(
            "відключення: {}",
            format_minute_intervals(&merged_mandatory)
        ));
    }
    if !merged_probable.is_empty() {
        parts.push(format!(
            "можливі: {}",
            format_minute_intervals(&merged_probable)
        ));
    }
    if parts.is_empty() {
        "відключень за графіком не очікується".to_string()
    } else {
        parts.join("; ")
    }
}

fn merge_minute_chunks(mut chunks: Vec<(i32, i32)>) -> Vec<(i32, i32)> {
    chunks.retain(|&(s, e)| e > s);
    chunks.sort_by_key(|&(s, _)| s);
    let mut merged: Vec<(i32, i32)> = Vec::new();
    for (s, e) in chunks {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn format_minute_intervals(intervals: &[(i32, i32)]) -> String {
    intervals
        .iter()
        .map(|&(s, e)| {
            let sc = s.clamp(0, 24 * 60);
            let ec = e.clamp(0, 24 * 60);
            format!(
                "{:02}:{:02}-{:02}:{:02}",
                sc / 60,
                sc % 60,
                ec / 60,
                ec % 60
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn build_replay_schedule_change_details(
    previous: &ReplayScheduleSnapshot,
    current: &ReplayScheduleSnapshot,
    tz: Tz,
    event_ts_utc: DateTime<Utc>,
) -> Vec<ScheduleSlotsChangeDetail> {
    let mut details = Vec::new();
    for (&epoch, prev_sum) in &previous.day_summary_by_epoch {
        let Some(curr_sum) = current.day_summary_by_epoch.get(&epoch) else {
            continue;
        };
        if is_replay_unavailable_summary(prev_sum) || is_replay_unavailable_summary(curr_sum) {
            continue;
        }
        let day_label = resolve_publish_day_label(epoch, tz, event_ts_utc)
            .map(str::to_string)
            .unwrap_or_else(|| {
                DateTime::<Utc>::from_timestamp(epoch, 0)
                    .map(|dt| dt.with_timezone(&tz).format("%d.%m.%Y").to_string())
                    .unwrap_or_else(|| epoch.to_string())
            });
        details.push(ScheduleSlotsChangeDetail {
            day_epoch: epoch,
            day_label,
            previous_summary: prev_sum.clone(),
            current_summary: curr_sum.clone(),
        });
    }
    details
}

fn filter_meaningful_schedule_change_details(
    details: &[ScheduleSlotsChangeDetail],
    now_utc: DateTime<Utc>,
    tz: Tz,
) -> Vec<ScheduleSlotsChangeDetail> {
    details
        .iter()
        .filter(|d| {
            let prev = ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                Some(&d.previous_summary),
                d.day_epoch,
                now_utc,
                tz,
            );
            let curr = ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                Some(&d.current_summary),
                d.day_epoch,
                now_utc,
                tz,
            );
            prev != curr
        })
        .cloned()
        .collect()
}

pub(super) fn try_find_latest_schedule_cancellation_change(
    entries: &[ResolvedAddressScheduleEntry],
    captured_from_utc: DateTime<Utc>,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> (Option<(DateTime<Utc>, String)>, usize) {
    let _ = now_utc;
    if entries.len() < 2 {
        return (None, 0);
    }
    let mut ordered: Vec<&ResolvedAddressScheduleEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.entry_id);
    // Restrict comparisons to the latest address stream so changing a subscription's
    // address/group does not fabricate a schedule cancellation between unrelated streams.
    let latest_stream_key = ordered
        .last()
        .map(|entry| build_replay_stream_bucket_key(entry));
    if let Some(ref stream_key) = latest_stream_key {
        ordered.retain(|entry| build_replay_stream_bucket_key(entry) == *stream_key);
    }

    let mut parse_failures = 0usize;
    let mut latest: Option<(DateTime<Utc>, String)> = None;

    for pair in ordered.windows(2) {
        let [prev, curr] = pair else {
            continue;
        };
        if curr.captured_at_utc < captured_from_utc {
            continue;
        }
        let ps = try_parse_replay_snapshot(prev);
        let cs = try_parse_replay_snapshot(curr);
        if (ps.is_none() && !prev.schedule_json.trim().is_empty())
            || (cs.is_none() && !curr.schedule_json.trim().is_empty())
        {
            parse_failures += 1;
        }
        let (Some(ps), Some(cs)) = (ps, cs) else {
            continue;
        };
        if !ps.group_key.eq_ignore_ascii_case(&cs.group_key) {
            continue;
        }
        let raw = build_replay_schedule_change_details(&ps, &cs, tz, curr.captured_at_utc);
        let meaningful =
            filter_meaningful_schedule_change_details(&raw, curr.captured_at_utc, tz);
        if let Some(cancel_msg) =
            try_build_schedule_cancellation_text(&meaningful, curr.captured_at_utc, tz)
        {
            latest = Some((curr.captured_at_utc, cancel_msg));
        }
    }

    (latest, parse_failures)
}

fn try_build_schedule_cancellation_text(
    details: &[ScheduleSlotsChangeDetail],
    now_utc: DateTime<Utc>,
    tz: Tz,
) -> Option<String> {
    if details.is_empty() {
        return None;
    }
    let mut sorted = details.to_vec();
    sorted.sort_by_key(|d| d.day_epoch);

    let mut unique_labels: Vec<String> = Vec::new();
    for change in &sorted {
        let prev_norm = normalize_schedule_summary_for_strict_notification(
            &ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                Some(&change.previous_summary),
                change.day_epoch,
                now_utc,
                tz,
            ),
        );
        let curr_norm = normalize_schedule_summary_for_strict_notification(
            &ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                Some(&change.current_summary),
                change.day_epoch,
                now_utc,
                tz,
            ),
        );
        let had_outage = !extract_outage_intervals(&prev_norm).is_empty();
        let no_outages_now = curr_norm.eq_ignore_ascii_case("немає");
        if !had_outage || !no_outages_now {
            return None;
        }
        let label = change
            .day_label
            .strip_prefix("На ")
            .unwrap_or(&change.day_label)
            .trim()
            .to_string();
        if !label.is_empty() && !unique_labels.contains(&label) {
            unique_labels.push(label);
        }
    }

    if unique_labels.is_empty() {
        return None;
    }
    if let [only] = unique_labels.as_slice() {
        Some(format!(
            "✅ Графік погодинних відключень скасовано на {only}."
        ))
    } else {
        Some(format!(
            "✅ Графік погодинних відключень скасовано на дні: {}.",
            unique_labels.join(", ")
        ))
    }
}

fn build_replay_image_render_data(
    change: &ReplayDetectedChange,
) -> Option<ReplayScheduleImageRenderData> {
    if change.current_group_key.trim().is_empty() || change.current_schedule_json.trim().is_empty()
    {
        return None;
    }
    let (normalized_json, available_epochs) = normalize_replay_schedule_for_render(
        &change.current_schedule_json,
        &change.current_group_key,
    )?;

    let preferred: Vec<i64> = change
        .schedule_change_details
        .iter()
        .map(|d| d.day_epoch)
        .filter(|&e| e > 0)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let selected = if !preferred.is_empty() {
        preferred
    } else {
        available_epochs
            .into_iter()
            .filter(|&e| e > 0)
            .take(2)
            .collect()
    };
    if selected.is_empty() {
        return None;
    }

    Some(ReplayScheduleImageRenderData {
        schedule_json: normalized_json,
        group_key: change.current_group_key.clone(),
        group_label: build_manual_group_label(&change.current_group_key),
        day_epochs: selected,
    })
}

fn normalize_replay_schedule_for_render(
    raw_json: &str,
    group_key: &str,
) -> Option<(String, Vec<i64>)> {
    let root: Value = serde_json::from_str(raw_json).ok()?;
    if let (Some(fact), Some(_preset)) = (
        root.get("fact").and_then(Value::as_object),
        root.get("preset").and_then(Value::as_object),
    ) {
        let mut epochs: Vec<i64> = fact
            .get("data")
            .and_then(Value::as_object)
            .map(|data| {
                data.keys()
                    .filter_map(|k| k.parse::<i64>().ok())
                    .filter(|&e| e > 0)
                    .collect()
            })
            .unwrap_or_default();
        epochs.sort_unstable();
        epochs.dedup();
        if epochs.is_empty() {
            return None;
        }
        return Some((root.to_string(), epochs));
    }

    let day_schedules = root.get("daySchedules")?.as_object()?;
    let mut parsed_days: Vec<(i64, Value)> = day_schedules
        .iter()
        .filter_map(|(k, v)| {
            let epoch = k.parse::<i64>().ok()?;
            (epoch > 0 && v.is_object()).then(|| (epoch, v.clone()))
        })
        .collect();
    parsed_days.sort_by_key(|(e, _)| *e);
    if parsed_days.is_empty() {
        return None;
    }

    let epochs: Vec<i64> = parsed_days.iter().map(|(e, _)| *e).collect();
    let today_epoch = root
        .get("todayEpoch")
        .and_then(Value::as_i64)
        .filter(|e| epochs.contains(e))
        .or_else(|| epochs.first().copied())?;

    let mut fact_data = Map::new();
    for (epoch, node) in parsed_days {
        let mut day_map = Map::new();
        day_map.insert(group_key.to_string(), node);
        fact_data.insert(epoch.to_string(), Value::Object(day_map));
    }

    let tz_slots = root
        .get("timeZoneSlots")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(build_default_replay_time_zone_slots);
    let time_types = root
        .get("timeTypes")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(build_default_replay_time_types);
    let group_label = root
        .get("groupLabel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| build_manual_group_label(group_key));
    let mut sch_names = Map::new();
    sch_names.insert(group_key.to_string(), Value::String(group_label));

    let payload = json!({
        "fact": {
            "today": today_epoch,
            "update": root.get("updateTimestamp").and_then(Value::as_str),
            "data": fact_data,
        },
        "preset": {
            "sch_names": sch_names,
            "time_zone": tz_slots,
            "time_type": time_types,
        }
    });

    Some((payload.to_string(), epochs))
}

fn build_default_replay_time_zone_slots() -> Value {
    let mut map = Map::new();
    for hour in 0..24 {
        map.insert(
            (hour + 1).to_string(),
            json!([format!("{hour} - {}", hour + 1), format!("{hour:02}:00")]),
        );
    }
    Value::Object(map)
}

fn build_default_replay_time_types() -> Value {
    json!({
        "yes": "Є світло",
        "no": "Немає світла",
        "maybe": "Можливе відключення",
        "first": "Відключення (1 половина)",
        "second": "Відключення (2 половина)",
        "mfirst": "Можливе відключення (1 половина)",
        "msecond": "Можливе відключення (2 половина)"
    })
}

fn serialize_resolved_entries_jsonl(entries: &[ResolvedAddressScheduleEntry]) -> String {
    let mut ordered: Vec<&ResolvedAddressScheduleEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.entry_id);

    let mut out = String::new();
    for entry in ordered {
        let row = json!({
            "entryId": entry.entry_id,
            "capturedAtUtc": format_iso8601_o(entry.captured_at_utc),
            "regionId": entry.region_id,
            "subscriptionKey": entry.subscription_key,
            "city": entry.city,
            "street": entry.street,
            "house": entry.house,
            "resolvedHouseKey": entry.resolved_house_key,
            "groupKey": entry.group_key,
            "scheduleJson": entry.schedule_json,
            "addressLookupJson": entry.address_lookup_json,
            "outageInfo": entry.outage_info,
            "outageSubType": entry.outage_sub_type,
            "outageStartDate": entry.outage_start_date,
            "outageEndDate": entry.outage_end_date,
            "outageUpdateTimestamp": entry.outage_update_timestamp,
        });
        out.push_str(&row.to_string());
        out.push('\n');
    }
    out
}

fn build_replay_catalog_cache(
    db_path: &str,
    stats: &[ResolvedAddressScheduleAddressStat],
) -> ReplayCatalogCache {
    let stat_to_entry =
        |stat: &ResolvedAddressScheduleAddressStat, resolved: bool| ResolvedAddressScheduleEntry {
            subscription_key: stat.subscription_key.clone(),
            region_id: stat.region_id.clone(),
            city: stat.city.clone(),
            street: stat.street.clone(),
            house: stat.house.clone(),
            resolved_house_key: if resolved {
                stat.resolved_house_key.clone()
            } else {
                None
            },
            ..ResolvedAddressScheduleEntry::default()
        };

    let mut grouped: HashMap<String, Vec<&ResolvedAddressScheduleAddressStat>> = HashMap::new();
    for stat in stats {
        if stat.subscription_key.trim().is_empty() {
            continue;
        }
        let stream = resolve_replay_address_stream_id(&stat_to_entry(stat, true));
        let key = format!(
            "{}|{stream}",
            stat.subscription_key.trim().to_ascii_lowercase()
        );
        grouped.entry(key).or_default().push(stat);
    }

    let mut items = Vec::new();
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut alias_last_id: HashMap<String, i64> = HashMap::new();

    for group in grouped.values() {
        let Some(first) = group.iter().min_by_key(|s| s.first_entry_id) else {
            continue;
        };
        let Some(last) = group.iter().max_by_key(|s| s.last_entry_id) else {
            continue;
        };
        let last_entry = stat_to_entry(last, true);
        let stream = resolve_replay_address_stream_id(&last_entry);
        for raw in group {
            let raw_stream = resolve_replay_address_stream_id(&stat_to_entry(raw, false));
            let alias_key = format!(
                "{}|{raw_stream}",
                raw.subscription_key.trim().to_ascii_lowercase()
            );
            if alias_last_id
                .get(&alias_key)
                .is_none_or(|&prev| raw.last_entry_id > prev)
            {
                aliases.insert(alias_key.clone(), stream.clone());
                alias_last_id.insert(alias_key, raw.last_entry_id);
            }
        }
        let count: i64 = group.iter().map(|s| i64::from(s.entry_count)).sum();
        items.push(ReplayableSubscriptionSummary {
            subscription_key: last.subscription_key.trim().to_string(),
            address_label: build_resolved_address_label(&last_entry),
            address_stream_id: stream,
            entry_count: count.min(i64::from(i32::MAX)) as i32,
            replayable_change_count: None,
            first_captured_at_utc: Some(first.first_captured_at_utc),
            last_captured_at_utc: Some(last.last_captured_at_utc),
            resolve_raw_alias: false,
        });
    }

    ReplayCatalogCache {
        db_path: db_path.to_string(),
        loaded_at_utc: Utc::now(),
        items,
        aliases,
    }
}

fn build_replay_catalog_view(
    state: &BotPersistentState,
    cached: Option<&ReplayCatalogCache>,
) -> Vec<ReplayableSubscriptionSummary> {
    let mut map: HashMap<String, ReplayableSubscriptionSummary> = HashMap::new();
    if let Some(cache) = cached {
        for item in &cache.items {
            if item.entry_count >= 2 {
                let key = format!(
                    "{}|{}",
                    item.subscription_key.to_ascii_lowercase(),
                    item.address_stream_id
                );
                map.insert(key, item.clone());
            }
        }
    }

    for row in state.subscriptions.values() {
        let raw_entry = ResolvedAddressScheduleEntry {
            region_id: row.region_id.clone(),
            city: row.city.clone(),
            street: row.street.clone(),
            house: row.house.clone(),
            ..ResolvedAddressScheduleEntry::default()
        };
        let mut stream = resolve_replay_address_stream_id(&raw_entry);
        let mut resolve_raw_alias = true;
        let alias_lookup = format!("{}|{stream}", row.subscription_id.to_ascii_lowercase());
        if let Some(resolved) = cached.and_then(|c| c.aliases.get(&alias_lookup)) {
            stream = resolved.clone();
            resolve_raw_alias = false;
        }
        let key = format!("{}|{stream}", row.subscription_id.to_ascii_lowercase());
        if let Some(existing) = map.get_mut(&key) {
            existing.address_label = row.address_label.clone();
        } else {
            map.insert(
                key,
                ReplayableSubscriptionSummary {
                    subscription_key: row.subscription_id.clone(),
                    address_label: row.address_label.clone(),
                    address_stream_id: stream,
                    entry_count: 0,
                    replayable_change_count: None,
                    first_captured_at_utc: None,
                    last_captured_at_utc: None,
                    resolve_raw_alias,
                },
            );
        }
    }

    let mut list: Vec<ReplayableSubscriptionSummary> = map.into_values().collect();
    list.sort_by(|a, b| {
        b.last_captured_at_utc
            .cmp(&a.last_captured_at_utc)
            .then_with(|| ordinal_ignore_case_cmp(&a.subscription_key, &b.subscription_key))
            .then_with(|| ordinal_ignore_case_cmp(&a.address_label, &b.address_label))
    });
    list
}

fn filter_replay_selection(
    entries: &[ResolvedAddressScheduleEntry],
    stream_id: &str,
    resolve_raw_alias: bool,
) -> Vec<ResolvedAddressScheduleEntry> {
    let matching: Vec<ResolvedAddressScheduleEntry> = entries
        .iter()
        .filter(|e| resolve_replay_address_stream_id(e) == stream_id)
        .cloned()
        .collect();
    if !resolve_raw_alias {
        return matching;
    }
    let latest = entries
        .iter()
        .filter(|e| {
            let raw = ResolvedAddressScheduleEntry {
                region_id: e.region_id.clone(),
                city: e.city.clone(),
                street: e.street.clone(),
                house: e.house.clone(),
                ..ResolvedAddressScheduleEntry::default()
            };
            resolve_replay_address_stream_id(&raw) == stream_id
        })
        .max_by_key(|e| e.entry_id);
    let Some(latest_entry) = latest else {
        return matching;
    };
    let canonical = resolve_replay_address_stream_id(latest_entry);
    entries
        .iter()
        .filter(|e| resolve_replay_address_stream_id(e) == canonical)
        .cloned()
        .collect()
}

fn build_replay_stream_bucket_key(entry: &ResolvedAddressScheduleEntry) -> String {
    let sub = if entry.subscription_key.trim().is_empty() {
        "<unknown>"
    } else {
        entry.subscription_key.trim()
    };
    format!("{sub}|{}", resolve_replay_address_stream_id(entry))
}

fn normalize_replay_address_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
}

fn build_resolved_address_label(entry: &ResolvedAddressScheduleEntry) -> String {
    let city = entry.city.trim();
    let right = [entry.street.trim(), entry.house.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if city.is_empty() {
        right
    } else if right.is_empty() {
        city.to_string()
    } else {
        format!("{city}, {right}")
    }
}

fn build_replay_subscription_button_text(item: &ReplayableSubscriptionSummary) -> String {
    let addr = if item.address_label.trim().is_empty() {
        item.subscription_key.as_str()
    } else {
        item.address_label.trim()
    };
    let text = match item.replayable_change_count {
        Some(changes) => format!("{addr} ({changes})"),
        None => addr.to_string(),
    };
    truncate_text_for_message(&text, 42)
}

fn resolve_replay_target_chat_id(
    config: &BotRuntimeConfig,
    fallback_chat_id: i64,
    override_chat_id: Option<&str>,
) -> String {
    if let Some(ov) = override_chat_id.map(str::trim).filter(|s| !s.is_empty()) {
        return ov.to_string();
    }
    let configured = config.bot.replay_notification_chat_id.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    fallback_chat_id.to_string()
}

fn resolve_replay_target_thread_id(
    config: &BotRuntimeConfig,
    override_thread_id: Option<i32>,
) -> Option<i32> {
    override_thread_id.filter(|&id| id > 0).or_else(|| {
        config
            .bot
            .replay_notification_message_thread_id
            .filter(|&id| id > 0)
    })
}

fn resolve_replay_outage_key(
    entry: &ResolvedAddressScheduleEntry,
    normalized_info: Option<&str>,
    allow_text_fallback: bool,
) -> Option<String> {
    if let Some(from_fields) = build_outage_info_change_key(
        entry.outage_sub_type.as_deref(),
        entry.outage_end_date.as_deref(),
    ) {
        return Some(from_fields);
    }
    if allow_text_fallback {
        extract_outage_info_change_key(normalized_info)
    } else {
        None
    }
}

fn build_outage_info_change_notification(
    address_label: &str,
    include_address: bool,
    previous_info: Option<&str>,
    current_info: Option<&str>,
) -> String {
    let fmt = |v: Option<&str>| -> String {
        let raw = v
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("немає");
        format!(
            "\"{}\"",
            sanitize_for_telegram_html(&truncate_text_for_message(raw, 180))
        )
    };
    let prev = fmt(previous_info);
    let curr = fmt(current_info);
    if include_address {
        format!(
            "ℹ️ Для адреси {} змінилась додаткова інформація: {prev} → {curr}.",
            sanitize_for_telegram_html(address_label)
        )
    } else {
        format!("ℹ️ Змінилась додаткова інформація: {prev} → {curr}.")
    }
}

fn append_replay_event_timestamp(message: &str, captured_at_utc: DateTime<Utc>, tz: Tz) -> String {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let local_ts = captured_at_utc
        .with_timezone(&tz)
        .format("%d.%m.%Y %H:%M:%S");
    format!("{trimmed}\n🕒 Час події: {local_ts}")
}

fn append_replay_event_timestamp_to_caption(
    caption: &str,
    captured_at_utc: DateTime<Utc>,
    tz: Tz,
) -> String {
    let with_ts = append_replay_event_timestamp(caption, captured_at_utc, tz);
    if with_ts.chars().count() <= 1024 {
        return with_ts;
    }
    let suffix = format!(
        "\n🕒 Час події: {}",
        captured_at_utc
            .with_timezone(&tz)
            .format("%d.%m.%Y %H:%M:%S")
    );
    let suffix_len = suffix.chars().count();
    let max_main = 1024usize.saturating_sub(suffix_len);
    if max_main == 0 {
        return truncate_diagnostic_text(&with_ts, 1024);
    }
    let main_part = truncate_diagnostic_text(caption, max_main);
    format!("{main_part}{suffix}")
}

fn is_replay_unavailable_summary(summary: &str) -> bool {
    let trimmed = summary.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("дані графіка недоступні")
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .and_then(|_| value.get(prefix.len()..))
}

#[cfg(test)]
mod privacy_tests {
    use super::*;

    #[test]
    fn replay_never_uses_historical_address_or_exports_an_alias_to_another_chat() {
        let event = ReplayDetectedChange {
            entry_id: 1,
            captured_at_utc: Utc::now(),
            subscription_key: "S1".into(),
            address_label: "Історична адреса".into(),
            previous_group_key: "GPV1.1".into(),
            current_group_key: "GPV1.1".into(),
            group_changed: false,
            schedule_change_details: Vec::new(),
            outage_info_changed: true,
            previous_outage_info: None,
            current_outage_info: Some("Аварія".into()),
            current_schedule_json: String::new(),
        };
        for (show, chat_id, thread_id, label) in [
            (false, "-1001", Some(7), ""),
            (true, "-1001", Some(7), "ОСББ"),
            (true, "-1002", Some(7), ""),
            (true, "-1001", None, ""),
        ] {
            let sub = ChannelSubscriptionState {
                enabled: true,
                channel_chat_id: "-1001".into(),
                message_thread_id: Some(7),
                address_label: "Поточна адреса".into(),
                notify_on_outage_info_changes: true,
                post_appearance_settings: Some(PostAppearanceSettings {
                    show_address_line: show,
                    custom_address_text: Some("ОСББ".into()),
                    ..PostAppearanceSettings::default()
                }),
                ..ChannelSubscriptionState::default()
            };
            let events = build_replay_events(
                std::slice::from_ref(&event),
                &HashMap::from([("S1".into(), sub)]),
                chat_id,
                thread_id,
            );
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].address_label, label);
            assert!(!events[0].message.contains("Історична адреса"));
            assert!(!events[0].message.contains("Поточна адреса"));
            assert_eq!(events[0].message.contains("ОСББ"), !label.is_empty());
        }
    }
}
