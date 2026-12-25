//! Admin panel user inspector, audience totals, 15-minute chat insights cache,
//! paginated users & user addresses views, and admin subscription enable/disable toggle.
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs` (lines 10305–10822, 12019–12375),
//! `AdminLoading.cs`, and `SourceSync.cs` (`AppendAdminRegionStatuses`).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use futures_util::stream::{self, StreamExt};
use tracing::info;

use dtek_core::comparers::ordinal_ignore_case_cmp;
use dtek_core::models::{BotPersistentState, ChannelSubscriptionState};

use crate::admin::{
    diagnostic_text, format_admin_timestamp, format_topic_display_text,
    resolve_subscription_group_text_for_ui, send_or_edit_inline_keyboard, send_private_text_safe,
    truncate_diagnostic_text, truncate_text_for_message, AdminRuntime, ADMIN_ADDRESSES_PAGE_SIZE,
    ADMIN_CHAT_INSIGHTS_CLEANUP_INTERVAL_SECS, ADMIN_CHAT_INSIGHTS_FETCH_CONCURRENCY,
    ADMIN_CHAT_INSIGHTS_MAX_ENTRIES, ADMIN_CHAT_INSIGHTS_TTL_SECS, ADMIN_USERS_PAGE_SIZE,
    ADMIN_USER_BUTTON_TEXT_MAX_LEN, TELEGRAM_TEXT_SAFE_MAX_LEN,
};
use crate::error::BotResult;
use crate::parsing::{compact_manage_selector, sanitize_for_telegram_html};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton};
use crate::state::{AdminChatInsights, BotRuntimeState};

/// Aggregated summary of one user's subscriptions and active setup sessions for `/admin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminUserSummary {
    pub user_id: i64,
    pub address_count: usize,
    pub enabled_address_count: usize,
    pub disabled_address_count: usize,
    pub error_address_count: usize,
    pub setup_session_count: usize,
    pub last_activity_utc: Option<DateTime<Utc>>,
}

/// Aggregated Telegram audience totals across all configured private chats, channels, and groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminAudienceTotals {
    pub total_audience: i64,
    pub private_chats: usize,
    pub channel_chats: usize,
    pub group_chats: usize,
    pub channel_audience: i64,
    pub group_audience: i64,
    pub chats_with_failed_stats: usize,
}

/// Aggregates `AdminUserSummary` rows ordered by `address_count DESC`, `error_address_count DESC`, `user_id ASC`.
#[must_use]
pub fn get_admin_user_summaries(state: &BotPersistentState) -> Vec<AdminUserSummary> {
    struct SubAgg {
        address_count: usize,
        enabled: usize,
        disabled: usize,
        errors: usize,
        last_activity: Option<DateTime<Utc>>,
    }

    let mut by_user: HashMap<i64, SubAgg> = HashMap::new();
    for sub in state.subscriptions.values() {
        let entry = by_user.entry(sub.owner_user_id).or_insert(SubAgg {
            address_count: 0,
            enabled: 0,
            disabled: 0,
            errors: 0,
            last_activity: None,
        });
        entry.address_count += 1;
        if sub.enabled {
            entry.enabled += 1;
        } else {
            entry.disabled += 1;
        }
        if sub
            .last_sync_error
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty())
        {
            entry.errors += 1;
        }
        entry.last_activity = max_opt_datetime(entry.last_activity, Some(sub.updated_at_utc));
    }

    let mut setup_by_user: HashMap<i64, (usize, Option<DateTime<Utc>>)> = HashMap::new();
    for session in state.setup_sessions.values() {
        if session.user_id == 0 {
            continue;
        }
        let entry = setup_by_user.entry(session.user_id).or_insert((0, None));
        entry.0 += 1;
        entry.1 = max_opt_datetime(entry.1, Some(session.updated_at_utc));
    }

    let mut user_ids: BTreeSet<i64> = by_user.keys().copied().collect();
    user_ids.extend(setup_by_user.keys().copied());

    let mut summaries: Vec<AdminUserSummary> = user_ids
        .into_iter()
        .map(|user_id| {
            let sub_agg = by_user.get(&user_id);
            let setup_agg = setup_by_user.get(&user_id);
            let last_activity_utc = max_opt_datetime(
                sub_agg.and_then(|s| s.last_activity),
                setup_agg.and_then(|s| s.1),
            );
            AdminUserSummary {
                user_id,
                address_count: sub_agg.map_or(0, |s| s.address_count),
                enabled_address_count: sub_agg.map_or(0, |s| s.enabled),
                disabled_address_count: sub_agg.map_or(0, |s| s.disabled),
                error_address_count: sub_agg.map_or(0, |s| s.errors),
                setup_session_count: setup_agg.map_or(0, |s| s.0),
                last_activity_utc,
            }
        })
        .collect();

    summaries.sort_by(|a, b| {
        b.address_count
            .cmp(&a.address_count)
            .then_with(|| b.error_address_count.cmp(&a.error_address_count))
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    summaries
}

/// Returns subscriptions owned by `owner_user_id` sorted by channel display name, address label, and ID.
#[must_use]
pub fn get_subscriptions_by_owner(
    state: &BotPersistentState,
    owner_user_id: i64,
) -> Vec<ChannelSubscriptionState> {
    let mut rows: Vec<ChannelSubscriptionState> = state
        .subscriptions
        .values()
        .filter(|sub| sub.owner_user_id == owner_user_id)
        .cloned()
        .collect();
    rows.sort_by(|a, b| {
        ordinal_ignore_case_cmp(&a.channel_display_name, &b.channel_display_name)
            .then_with(|| ordinal_ignore_case_cmp(&a.address_label, &b.address_label))
            .then_with(|| ordinal_ignore_case_cmp(&a.subscription_id, &b.subscription_id))
    });
    rows
}

/// Builds inline button text for one admin user entry (<= 42 chars).
#[must_use]
pub fn build_admin_user_button_text(summary: &AdminUserSummary) -> String {
    let count_label = if summary.enabled_address_count == summary.address_count {
        format!("адрес: {}", summary.address_count)
    } else {
        format!(
            "адрес: {}/{}",
            summary.enabled_address_count, summary.address_count
        )
    };
    let alerts_label = if summary.error_address_count > 0 {
        format!(" ⚠{}", summary.error_address_count)
    } else {
        String::new()
    };
    let setup_label = if summary.setup_session_count > 0 {
        format!(" 🧩{}", summary.setup_session_count)
    } else {
        String::new()
    };
    let value = format!(
        "👤 {} ({count_label}){alerts_label}{setup_label}",
        summary.user_id
    );
    truncate_text_for_message(&value, ADMIN_USER_BUTTON_TEXT_MAX_LEN)
}

/// Trims `admin_chat_insights` cache if 5 minutes elapsed or entry count exceeds 2000.
pub fn cleanup_admin_chat_insights_cache(
    state: &mut BotRuntimeState,
    admin: &mut AdminRuntime,
    now_utc: DateTime<Utc>,
) {
    let should_cleanup_by_time = now_utc >= admin.next_insights_cleanup_utc;
    let should_trim_by_size = state.admin_chat_insights.len() > ADMIN_CHAT_INSIGHTS_MAX_ENTRIES;
    if !should_cleanup_by_time && !should_trim_by_size {
        return;
    }

    if state.admin_chat_insights.len() > ADMIN_CHAT_INSIGHTS_MAX_ENTRIES {
        let overflow = state.admin_chat_insights.len() - ADMIN_CHAT_INSIGHTS_MAX_ENTRIES;
        let mut by_age: Vec<(String, DateTime<Utc>)> = state
            .admin_chat_insights
            .iter()
            .map(|(k, v)| (k.clone(), v.fetched_at_utc))
            .collect();
        by_age.sort_by_key(|(_, ts)| *ts);
        for (key, _) in by_age.into_iter().take(overflow) {
            state.admin_chat_insights.remove(&key);
            admin.chat_types.remove(&key);
            admin.audience_checked_at.remove(&key);
        }
    }

    admin.next_insights_cleanup_utc =
        now_utc + Duration::seconds(ADMIN_CHAT_INSIGHTS_CLEANUP_INTERVAL_SECS);
}

/// Fetches or reuses 15-minute cached `AdminChatInsights` and computes `AdminAudienceTotals`.
pub async fn build_admin_audience_totals(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
) -> AdminAudienceTotals {
    let unique_chat_ids = collect_unique_chat_ids(state);
    if unique_chat_ids.is_empty() {
        return AdminAudienceTotals::default();
    }
    if config.bot.bot_token.trim().is_empty() {
        return AdminAudienceTotals {
            chats_with_failed_stats: unique_chat_ids.len(),
            ..AdminAudienceTotals::default()
        };
    }

    refresh_chat_insights_if_needed(state, admin, ports, config, &unique_chat_ids, true).await;

    let mut totals = AdminAudienceTotals::default();
    {
        let st = state.borrow();
        let adm = admin.borrow();
        for chat_id in &unique_chat_ids {
            let Some(insights) = st.admin_chat_insights.get(chat_id) else {
                totals.chats_with_failed_stats += 1;
                continue;
            };
            if insights.failed {
                totals.chats_with_failed_stats += 1;
                continue;
            }
            let chat_type = adm
                .chat_types
                .get(chat_id)
                .map(String::as_str)
                .unwrap_or_else(|| infer_chat_type_from_id(chat_id));
            if is_private_chat_type(chat_type) {
                totals.private_chats += 1;
            } else if is_channel_chat_type(chat_type) {
                totals.channel_chats += 1;
                if let Some(subscribers) = insights.member_count {
                    totals.channel_audience += subscribers.max(0);
                } else {
                    totals.chats_with_failed_stats += 1;
                }
            } else if is_group_like_chat_type(chat_type) {
                totals.group_chats += 1;
                if let Some(members) = insights.member_count {
                    totals.group_audience += members.max(0);
                } else {
                    totals.chats_with_failed_stats += 1;
                }
            } else {
                totals.chats_with_failed_stats += 1;
            }
        }
    }

    totals.total_audience =
        (totals.private_chats as i64) + totals.channel_audience + totals.group_audience;
    totals
}

/// Resolves `https://t.me/<username>` links for public channels in `chat_ids`.
pub async fn build_public_channel_links(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_ids: &[String],
) -> HashMap<String, String> {
    let mut result = HashMap::new();
    if config.bot.bot_token.trim().is_empty() {
        return result;
    }

    let mut unique: Vec<String> = Vec::new();
    for raw in chat_ids {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !unique.iter().any(|c| c.eq_ignore_ascii_case(trimmed)) {
            unique.push(trimmed.to_string());
        }
    }
    if unique.is_empty() {
        return result;
    }

    refresh_chat_insights_if_needed(state, admin, ports, config, &unique, false).await;

    let st = state.borrow();
    let adm = admin.borrow();
    for chat_id in unique {
        let Some(insights) = st.admin_chat_insights.get(&chat_id) else {
            continue;
        };
        if insights.failed {
            continue;
        }
        let chat_type = adm
            .chat_types
            .get(&chat_id)
            .map(String::as_str)
            .unwrap_or_else(|| infer_chat_type_from_id(&chat_id));
        if !is_channel_chat_type(chat_type) {
            continue;
        }
        if let Some(link) = try_build_public_telegram_link(insights.username.as_deref()) {
            result.insert(chat_id, link);
        }
    }

    result
}

/// Parameters for rendering a user's subscriptions/addresses page inside `/admin`.
#[derive(Debug, Clone, Copy)]
pub struct AdminUserAddressesView<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub target_user_id: i64,
    pub requested_page_index: i32,
    pub return_users_page: i32,
    pub edit_message_id: Option<i32>,
    pub notice: Option<&'a str>,
}

/// Parameters for toggling a user's subscription from `/admin`.
#[derive(Debug, Clone, Copy)]
pub struct AdminSubscriptionToggle<'a> {
    pub chat_id: i64,
    pub admin_user_id: i64,
    pub subscription_id: &'a str,
    pub target_user_id: i64,
    pub addresses_page: i32,
    pub return_users_page: i32,
    pub edit_message_id: Option<i32>,
}

/// Renders `/admin` main users list (8 users/page) with audience stats, region sync status,
/// recent delivery metrics summary, and admin section navigation buttons.
pub async fn render_admin_users_list(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    requested_page_index: i32,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
) -> BotResult<()> {
    let state = ctx.state;
    let admin = ctx.admin;
    let ports = ctx.ports;
    let config = ctx.config;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let audience_totals = build_admin_audience_totals(state, admin, ports, config).await;
    let recent_metrics = ports
        .ops_store
        .load_delivery_overview(&config.state_db_path())
        .await
        .unwrap_or_default();
    let queue = ports
        .ops_store
        .queue_health(&config.state_db_path(), Utc::now())
        .await
        .ok()
        .flatten();

    let tz = config.time_zone();
    let (text, rows) = {
        let st = state.borrow();
        let users = get_admin_user_summaries(&st.persistent);
        let total_addresses: usize = users.iter().map(|u| u.address_count).sum();
        let total_enabled: usize = users.iter().map(|u| u.enabled_address_count).sum();
        let total_disabled: usize = users.iter().map(|u| u.disabled_address_count).sum();
        let active_errors = st
            .persistent
            .subscriptions
            .values()
            .filter(|s| {
                s.enabled
                    && s.last_sync_error
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty())
            })
            .count();
        let disabled_errors = st
            .persistent
            .subscriptions
            .values()
            .filter(|s| {
                !s.enabled
                    && s.last_sync_error
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty())
            })
            .count();
        let total_sessions: usize = users.iter().map(|u| u.setup_session_count).sum();

        let mut text = String::from("Адмінка: користувачі\n");
        if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(text, "{}", sanitize_for_telegram_html(n));
        }
        text.push('\n');
        let _ = writeln!(text, "Користувачів: {}", users.len());
        let _ = writeln!(
            text,
            "Адрес всього: {total_addresses} (активних: {total_enabled})"
        );
        let _ = writeln!(text, "Вимкнених адрес: {total_disabled}");
        if disabled_errors > 0 {
            let _ = writeln!(
                text,
                "Проблеми синхронізації серед активних: {active_errors} (вимкнених: {disabled_errors})"
            );
        } else {
            let _ = writeln!(
                text,
                "Проблеми синхронізації серед активних: {active_errors}"
            );
        }
        if active_errors > 0 {
            let _ = writeln!(text, "{}", super::metrics::sync_breakdown(&st));
        }
        super::metrics::append_delivery_health(
            &mut text,
            &st,
            crate::fsm::helpers::data_api_enabled(ports, config),
            queue.as_ref(),
        );
        let _ = writeln!(text, "Активних setup-сесій: {total_sessions}");
        let _ = writeln!(
            text,
            "Сума аудиторії: {} (особисті чати: {}, підписники каналів: {} у {} каналах, учасники груп: {} у {} групах)",
            audience_totals.total_audience,
            audience_totals.private_chats,
            audience_totals.channel_audience,
            audience_totals.channel_chats,
            audience_totals.group_audience,
            audience_totals.group_chats
        );
        if audience_totals.chats_with_failed_stats > 0 {
            let _ = writeln!(
                text,
                "Чатів без повної статистики: {}",
                audience_totals.chats_with_failed_stats
            );
        }
        append_admin_audience_timestamp(&mut text, &st, tz);
        append_admin_region_statuses(&mut text, &st.persistent, config, tz);
        crate::admin::metrics::append_schedule_delivery_metrics_summary(
            &mut text,
            &recent_metrics,
            &st,
            tz,
        );

        if users.is_empty() {
            text.push_str("\nНемає користувачів з даними.");
            let rows = vec![
                vec![InlineButton::callback("🔄 Оновити", "admin:users:0")],
                vec![InlineButton::callback(
                    "📊 Доставка графіків",
                    "admin:metrics:sources",
                )],
                vec![InlineButton::callback("🎨 Дизайни", "admin:designs:0")],
                vec![InlineButton::callback(
                    "🖼 Оновити картинки",
                    "admin:rephoto:0",
                )],
                vec![InlineButton::callback(
                    "📣 Розсилка активним",
                    "admin:bcast:0",
                )],
                vec![InlineButton::callback("🔁 Replay історія", "admin:rsubs:0")],
                vec![InlineButton::callback("🏠 Головне меню", "admin:menu:0")],
            ];
            (
                truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN),
                rows,
            )
        } else {
            let total_pages = users.len().div_ceil(ADMIN_USERS_PAGE_SIZE).max(1);
            let page_index = (requested_page_index.max(0) as usize).min(total_pages - 1);
            let start = page_index * ADMIN_USERS_PAGE_SIZE;
            let page_items = users
                .get(start..(start + ADMIN_USERS_PAGE_SIZE).min(users.len()))
                .unwrap_or_default();

            let _ = writeln!(text, "Сторінка: {}/{total_pages}", page_index + 1);
            text.push_str("Оберіть користувача:\n\n");

            for (offset, summary) in page_items.iter().enumerate() {
                let index = start + offset + 1;
                let last_activity = format_admin_timestamp(summary.last_activity_utc, tz);
                let _ = writeln!(text, "{index}. user_id: {}", summary.user_id);
                let _ = writeln!(
                    text,
                    "   адрес активних/всього: {}/{}",
                    summary.enabled_address_count, summary.address_count
                );
                if summary.disabled_address_count > 0 {
                    let _ = writeln!(
                        text,
                        "   вимкнено адрес: {}",
                        summary.disabled_address_count
                    );
                }
                if summary.error_address_count > 0 {
                    let _ = writeln!(text, "   з помилкою sync: {}", summary.error_address_count);
                }
                if summary.setup_session_count > 0 {
                    let _ = writeln!(text, "   setup-сесій: {}", summary.setup_session_count);
                }
                let _ = writeln!(text, "   остання активність: {last_activity}");
            }

            let mut rows: Vec<Vec<InlineButton>> = page_items
                .iter()
                .map(|summary| {
                    vec![InlineButton::callback(
                        build_admin_user_button_text(summary),
                        format!("admin:open:{}|{page_index}", summary.user_id),
                    )]
                })
                .collect();

            if total_pages > 1 {
                let mut nav = Vec::new();
                if page_index > 0 {
                    nav.push(InlineButton::callback(
                        "⬅️",
                        format!("admin:users:{}", page_index - 1),
                    ));
                }
                nav.push(InlineButton::callback(
                    format!("{}/{total_pages}", page_index + 1),
                    "admin:noop:list",
                ));
                if page_index + 1 < total_pages {
                    nav.push(InlineButton::callback(
                        "➡️",
                        format!("admin:users:{}", page_index + 1),
                    ));
                }
                rows.push(nav);
            }

            rows.push(vec![InlineButton::callback(
                "🔄 Оновити",
                format!("admin:users:{page_index}"),
            )]);
            rows.push(vec![InlineButton::callback(
                "📊 Доставка графіків",
                "admin:metrics:sources",
            )]);
            rows.push(vec![InlineButton::callback(
                "🎨 Дизайни",
                "admin:designs:0",
            )]);
            rows.push(vec![InlineButton::callback(
                "🖼 Оновити картинки",
                "admin:rephoto:0",
            )]);
            rows.push(vec![InlineButton::callback(
                "📣 Розсилка активним",
                format!("admin:bcast:{page_index}"),
            )]);
            rows.push(vec![InlineButton::callback(
                "🔁 Replay історія",
                "admin:rsubs:0",
            )]);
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
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &text, &rows).await?;
    Ok(())
}

/// Renders one user's addresses/subscriptions in `/admin` (8/page) with per-subscription toggle buttons.
pub async fn render_admin_user_addresses(
    ctx: crate::admin::AdminContext<'_>,
    view: AdminUserAddressesView<'_>,
) -> BotResult<()> {
    let state = ctx.state;
    let admin = ctx.admin;
    let ports = ctx.ports;
    let config = ctx.config;
    let AdminUserAddressesView {
        chat_id,
        user_id,
        target_user_id,
        requested_page_index,
        return_users_page,
        edit_message_id,
        notice,
    } = view;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let safe_return_page = return_users_page.max(0);
    let addresses = {
        let st = state.borrow();
        get_subscriptions_by_owner(&st.persistent, target_user_id)
    };

    let enabled_count = addresses.iter().filter(|s| s.enabled).count();
    let disabled_count = addresses.len() - enabled_count;
    let error_count = addresses
        .iter()
        .filter(|s| {
            s.last_sync_error
                .as_deref()
                .is_some_and(|e| !e.trim().is_empty())
        })
        .count();

    if addresses.is_empty() {
        let mut text = String::from("Адмінка: адреси користувача\n");
        if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(text, "{}", sanitize_for_telegram_html(n));
        }
        let _ = writeln!(text, "\nuser_id: {target_user_id}");
        let _ = writeln!(text, "Адрес всього: 0");
        let _ = writeln!(text, "Активних: 0, вимкнених: 0");
        let _ = writeln!(text, "З помилкою sync: 0");
        text.push_str("\nУ цього користувача немає адрес.");

        let rows = vec![
            vec![InlineButton::callback(
                "⬅️ До користувачів",
                format!("admin:users:{safe_return_page}"),
            )],
            vec![InlineButton::callback("🏠 Головне меню", "admin:menu:0")],
        ];
        let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
        let _ = send_or_edit_inline_keyboard(
            ports,
            config,
            chat_id,
            edit_message_id,
            &body,
            &rows,
        )
        .await?;
        return Ok(());
    }

    let total_pages = addresses.len().div_ceil(ADMIN_ADDRESSES_PAGE_SIZE).max(1);
    let page_index = (requested_page_index.max(0) as usize).min(total_pages - 1);
    let start = page_index * ADMIN_ADDRESSES_PAGE_SIZE;
    let page_items = addresses
        .get(start..(start + ADMIN_ADDRESSES_PAGE_SIZE).min(addresses.len()))
        .unwrap_or_default();

    let page_chat_ids: Vec<String> = page_items
        .iter()
        .map(|s| s.channel_chat_id.clone())
        .collect();
    let public_links =
        build_public_channel_links(state, admin, ports, config, &page_chat_ids).await;

    let tz = config.time_zone();
    let (text, rows) = {
        let st = state.borrow();
        let mut text = String::from("Адмінка: адреси користувача\n");
        if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(text, "{}", sanitize_for_telegram_html(n));
        }
        let _ = writeln!(text, "\nuser_id: {target_user_id}");
        let _ = writeln!(text, "Адрес всього: {}", addresses.len());
        let _ = writeln!(
            text,
            "Активних: {enabled_count}, вимкнених: {disabled_count}"
        );
        let _ = writeln!(text, "З помилкою sync: {error_count}");
        let _ = writeln!(text, "Сторінка адрес: {}/{total_pages}\n", page_index + 1);

        for (offset, item) in page_items.iter().enumerate() {
            let index = start + offset + 1;
            let icon = if item.enabled { "✅" } else { "⏸" };
            let _ = writeln!(
                text,
                "{index}. {icon} {}",
                sanitize_for_telegram_html(&item.address_label)
            );
            let _ = writeln!(
                text,
                "   id: {}",
                sanitize_for_telegram_html(&item.subscription_id)
            );
            let _ = writeln!(
                text,
                "   Чат: {}",
                sanitize_for_telegram_html(&item.channel_display_name)
            );
            let _ = writeln!(
                text,
                "   chat_id: {}",
                sanitize_for_telegram_html(&item.channel_chat_id)
            );
            if let Some(link) = public_links.get(item.channel_chat_id.trim()) {
                let _ = writeln!(text, "   канал: {}", sanitize_for_telegram_html(link));
            }
            if let Some(topic) = format_topic_display_text(item) {
                let _ = writeln!(text, "   topic: {}", sanitize_for_telegram_html(&topic));
            }
            let group_text = resolve_subscription_group_text_for_ui(item, "невідома");
            let ns = if item.notify_on_schedule_changes {
                "ON"
            } else {
                "OFF"
            };
            let no = if item.notify_on_outage_info_changes {
                "ON"
            } else {
                "OFF"
            };
            let del = if item.delete_old_message_on_schedule_update {
                "ON"
            } else {
                "OFF"
            };
            let _ = writeln!(
                text,
                "   група: {}",
                sanitize_for_telegram_html(&group_text)
            );
            let _ = writeln!(
                text,
                "   сповіщення: графік={ns}, дод.інфо={no}, видалення_старого={del}"
            );
            let _ = writeln!(text, "   опублікованих днів: {}", item.day_messages.len());
            let _ = writeln!(
                text,
                "   додано: {}",
                format_admin_timestamp(Some(item.created_at_utc), tz)
            );
            let _ = writeln!(
                text,
                "   оновлено: {}",
                format_admin_timestamp(Some(item.updated_at_utc), tz)
            );
            if let Some(err) = item
                .last_sync_error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let _ = writeln!(text, "   помилка sync: {}", diagnostic_text(Some(err), 120));
            }
            if let Some(region_state) = st.persistent.source_sync_regions.get(item.region_id.trim())
            {
                if let Some(note) = region_state
                    .last_status_note
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let _ = writeln!(text, "   стан регіону: {}", diagnostic_text(Some(note), 120));
                }
            }
        }

        let mut rows: Vec<Vec<InlineButton>> = page_items
            .iter()
            .map(|item| {
                let toggle_label = if item.enabled {
                    "⏸ Вимкнути"
                } else {
                    "▶️ Увімкнути"
                };
                let short_addr = if item.address_label.trim().is_empty() {
                    item.subscription_id.clone()
                } else {
                    truncate_text_for_message(&item.address_label, 30)
                };
                vec![InlineButton::callback(
                    format!("{toggle_label}: {short_addr}"),
                    format!(
                        "admin:utoggle:{}|{target_user_id}|{page_index}|{safe_return_page}",
                        compact_manage_selector(&item.subscription_id)
                    ),
                )]
            })
            .collect();

        if total_pages > 1 {
            let mut nav = Vec::new();
            if page_index > 0 {
                nav.push(InlineButton::callback(
                    "⬅️",
                    format!(
                        "admin:uaddrs:{target_user_id}|{}|{safe_return_page}",
                        page_index - 1
                    ),
                ));
            }
            nav.push(InlineButton::callback(
                format!("{}/{total_pages}", page_index + 1),
                "admin:noop:addrs",
            ));
            if page_index + 1 < total_pages {
                nav.push(InlineButton::callback(
                    "➡️",
                    format!(
                        "admin:uaddrs:{target_user_id}|{}|{safe_return_page}",
                        page_index + 1
                    ),
                ));
            }
            rows.push(nav);
        }

        rows.push(vec![
            InlineButton::callback(
                "🔄 Оновити",
                format!("admin:uaddrs:{target_user_id}|{page_index}|{safe_return_page}"),
            ),
            InlineButton::callback(
                "⬅️ До користувачів",
                format!("admin:users:{safe_return_page}"),
            ),
        ]);
        rows.push(vec![InlineButton::callback(
            "🔁 Replay історія",
            "admin:rsubs:0",
        )]);
        rows.push(vec![InlineButton::callback(
            "🏠 Головне меню",
            "admin:menu:0",
        )]);

        (
            truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN),
            rows,
        )
    };

    let _ =
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &text, &rows).await?;
    Ok(())
}

/// Toggles `enabled` on a subscription from the admin panel, notifies owner when disabled, and re-renders.
pub async fn toggle_admin_user_subscription(
    ctx: crate::admin::AdminContext<'_>,
    req: AdminSubscriptionToggle<'_>,
) -> BotResult<()> {
    let state = ctx.state;
    let ports = ctx.ports;
    let config = ctx.config;
    let AdminSubscriptionToggle {
        chat_id,
        admin_user_id,
        subscription_id,
        target_user_id,
        addresses_page,
        return_users_page,
        edit_message_id,
    } = req;
    if !config.is_admin(admin_user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let toggled = {
        let mut st = state.borrow_mut();
        let resolved_key = if st.persistent.subscriptions.contains_key(subscription_id) {
            Some(subscription_id.to_string())
        } else if subscription_id.starts_with('~') {
            st.persistent
                .subscriptions
                .iter()
                .find(|(_, sub)| {
                    (target_user_id == 0 || sub.owner_user_id == target_user_id)
                        && compact_manage_selector(&sub.subscription_id) == subscription_id
                })
                .map(|(k, _)| k.clone())
        } else {
            None
        };
        if let Some(sub) = resolved_key
            .as_deref()
            .and_then(|k| st.persistent.subscriptions.get_mut(k))
        {
            sub.enabled = !sub.enabled;
            sub.updated_at_utc = Utc::now();
            let snapshot = (
                sub.subscription_id.clone(),
                sub.enabled,
                sub.owner_user_id,
                sub.address_label.clone(),
                sub.channel_display_name.clone(),
            );
            st.state_dirty = true;
            st.publish_snapshot();
            Some(snapshot)
        } else {
            None
        }
    };

    let Some((sub_id, enabled, owner_user_id, address_label, channel_display_name)) = toggled
    else {
        return render_admin_user_addresses(
            ctx,
            AdminUserAddressesView {
                chat_id,
                user_id: admin_user_id,
                target_user_id,
                requested_page_index: addresses_page,
                return_users_page,
                edit_message_id,
                notice: Some("Підписку не знайдено."),
            },
        )
        .await;
    };

    info!(
        admin_user_id,
        target_user_id,
        subscription_id = %sub_id,
        enabled,
        "Admin toggled subscription"
    );

    if !enabled && owner_user_id != 0 {
        let sub_label = sanitize_for_telegram_html(if address_label.trim().is_empty() {
            sub_id.as_str()
        } else {
            address_label.as_str()
        });
        let channel_label = if channel_display_name.trim().is_empty() {
            String::new()
        } else {
            format!(" (чат: {})", sanitize_for_telegram_html(&channel_display_name))
        };
        let owner_msg = format!(
            "Підписку вимкнено: {sub_label}{channel_label}\n\nЦей бот призначений для тестування. Щоб стабільно отримувати графік відключень — використовуйте @example_power_bot"
        );
        let _ = send_private_text_safe(ports, config, owner_user_id, &owner_msg).await;
    }

    let notice = if enabled {
        format!("Підписку {sub_id} увімкнено.")
    } else {
        format!("Підписку {sub_id} вимкнено.")
    };

    render_admin_user_addresses(
        ctx,
        AdminUserAddressesView {
            chat_id,
            user_id: admin_user_id,
            target_user_id,
            requested_page_index: addresses_page,
            return_users_page,
            edit_message_id,
            notice: Some(&notice),
        },
    )
    .await
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn collect_unique_chat_ids(state: &Rc<RefCell<BotRuntimeState>>) -> Vec<String> {
    let st = state.borrow();
    let mut ids: Vec<String> = Vec::new();
    for sub in st.persistent.subscriptions.values() {
        let trimmed = sub.channel_chat_id.trim();
        if !trimmed.is_empty() && !ids.iter().any(|c| c.eq_ignore_ascii_case(trimmed)) {
            ids.push(trimmed.to_string());
        }
    }
    ids
}

async fn refresh_chat_insights_if_needed(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_ids: &[String],
    include_audience: bool,
) {
    let now = Utc::now();
    let ttl = Duration::seconds(ADMIN_CHAT_INSIGHTS_TTL_SECS);
    let to_fetch: Vec<String> = {
        let mut st = state.borrow_mut();
        let mut adm = admin.borrow_mut();
        let mut pending = Vec::new();
        for id in chat_ids {
            // Positive numeric Telegram chat IDs are strictly private user chats (`member_count = 1`)
            // and never have public channel links, so resolve them locally without hitting Telegram API.
            if parse_numeric_private_chat_id(id).is_some() {
                let needs_local_refresh = st
                    .admin_chat_insights
                    .get(id)
                    .is_none_or(|cached| cached.failed || now - cached.fetched_at_utc > ttl);
                if needs_local_refresh {
                    st.admin_chat_insights.insert(
                        id.clone(),
                        AdminChatInsights {
                            fetched_at_utc: now,
                            member_count: Some(1),
                            username: None,
                            title: None,
                            failed: false,
                        },
                    );
                }
                adm.chat_types.insert(id.clone(), "private".to_owned());
                continue;
            }

            let needs_fetch = match st.admin_chat_insights.get(id) {
                None => true,
                Some(cached) => {
                    if now - cached.fetched_at_utc > ttl {
                        true
                    } else if cached.failed {
                        // Respect TTL for failed lookups (blocked/kicked/deleted chats) so opening
                        // `/admin` or switching pages does not hammer Telegram API every time.
                        false
                    } else if include_audience {
                        let ctype = adm
                            .chat_types
                            .get(id)
                            .map(String::as_str)
                            .unwrap_or_else(|| infer_chat_type_from_id(id));
                        !is_private_chat_type(ctype)
                            && cached.member_count.is_none()
                            && adm
                                .audience_checked_at
                                .get(id)
                                .is_none_or(|checked_at| now - *checked_at > ttl)
                    } else {
                        false
                    }
                }
            };
            if needs_fetch {
                pending.push(id.clone());
            }
        }
        if pending.is_empty() {
            cleanup_admin_chat_insights_cache(&mut st, &mut adm, now);
        }
        pending
    };

    if to_fetch.is_empty() {
        return;
    }

    let bot_token = config.bot.bot_token.as_str();
    let fresh_results: Vec<(String, AdminChatInsights, String)> = stream::iter(to_fetch)
        .map(|chat_id| async move {
            let (insights, chat_type) =
                fetch_single_chat_insights(ports, bot_token, &chat_id, include_audience).await;
            (chat_id, insights, chat_type)
        })
        .buffer_unordered(ADMIN_CHAT_INSIGHTS_FETCH_CONCURRENCY)
        .collect()
        .await;

    let now_after = Utc::now();
    let mut st = state.borrow_mut();
    let mut adm = admin.borrow_mut();
    for (id, fresh, chat_type) in fresh_results {
        if include_audience {
            adm.audience_checked_at
                .insert(id.clone(), fresh.fetched_at_utc);
        }
        if let Some(prev) = st.admin_chat_insights.get(&id).cloned() {
            if !prev.failed {
                if fresh.failed {
                    // Keep last known good values after a transient failure, while advancing
                    // `fetched_at_utc` so we do not retry on every click before TTL elapses.
                    let kept = AdminChatInsights {
                        fetched_at_utc: fresh.fetched_at_utc,
                        ..prev
                    };
                    st.admin_chat_insights.insert(id, kept);
                    continue;
                }
                let merged = AdminChatInsights {
                    fetched_at_utc: fresh.fetched_at_utc,
                    member_count: fresh.member_count.or(prev.member_count),
                    username: fresh.username,
                    title: fresh.title.or(prev.title),
                    failed: false,
                };
                st.admin_chat_insights.insert(id.clone(), merged);
                if !chat_type.is_empty() {
                    adm.chat_types.insert(id, chat_type);
                }
                continue;
            }
        }
        st.admin_chat_insights.insert(id.clone(), fresh);
        if !chat_type.is_empty() {
            adm.chat_types.insert(id, chat_type);
        }
    }
    cleanup_admin_chat_insights_cache(&mut st, &mut adm, now_after);
}

async fn fetch_single_chat_insights(
    ports: &BotPorts,
    bot_token: &str,
    chat_id: &str,
    include_audience: bool,
) -> (AdminChatInsights, String) {
    let now = Utc::now();
    // For numeric non-private chat IDs (groups/channels), fetch `getChat` and
    // `getChatMemberCount` concurrently in one round-trip when audience stats are needed.
    let speculative_member_count =
        include_audience && chat_id.trim().parse::<i64>().is_ok_and(|id| id < 0);

    let (chat_res, prefetched_member_res) = if speculative_member_count {
        let (c, m) = tokio::join!(
            ports.telegram.get_chat(bot_token, chat_id),
            ports.telegram.get_chat_member_count(bot_token, chat_id),
        );
        (c, Some(m))
    } else {
        (ports.telegram.get_chat(bot_token, chat_id).await, None)
    };

    let Ok(chat_info) = chat_res else {
        return (
            AdminChatInsights {
                fetched_at_utc: now,
                member_count: None,
                username: None,
                title: None,
                failed: true,
            },
            String::new(),
        );
    };

    if !chat_info.success {
        return (
            AdminChatInsights {
                fetched_at_utc: now,
                member_count: None,
                username: None,
                title: None,
                failed: true,
            },
            String::new(),
        );
    }

    let resolved_id = chat_info
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(chat_id);
    let chat_type = normalize_chat_type(chat_info.chat_type.as_deref());
    let username = normalize_telegram_username(chat_info.username.as_deref());
    let title = chat_info.title.clone();

    if is_private_chat_type(&chat_type) {
        return (
            AdminChatInsights {
                fetched_at_utc: now,
                member_count: Some(1),
                username,
                title,
                failed: false,
            },
            chat_type,
        );
    }

    if !include_audience {
        return (
            AdminChatInsights {
                fetched_at_utc: now,
                member_count: None,
                username,
                title,
                failed: false,
            },
            chat_type,
        );
    }

    if !is_channel_chat_type(&chat_type) && !is_group_like_chat_type(&chat_type) {
        return (
            AdminChatInsights {
                fetched_at_utc: now,
                member_count: None,
                username,
                title,
                failed: false,
            },
            chat_type,
        );
    }

    let member_count = match prefetched_member_res {
        Some(Ok(info)) if info.success => Some(info.member_count.unwrap_or(0).max(0)),
        Some(_) if resolved_id.eq_ignore_ascii_case(chat_id.trim()) => None,
        _ => match ports
            .telegram
            .get_chat_member_count(bot_token, resolved_id)
            .await
        {
            Ok(info) if info.success => Some(info.member_count.unwrap_or(0).max(0)),
            _ => None,
        },
    };

    (
        AdminChatInsights {
            fetched_at_utc: now,
            member_count,
            username,
            title,
            failed: false,
        },
        chat_type,
    )
}

fn append_admin_audience_timestamp(text: &mut String, state: &BotRuntimeState, tz: Tz) {
    let mut oldest: Option<DateTime<Utc>> = None;
    for sub in state.persistent.subscriptions.values() {
        let cid = sub.channel_chat_id.trim();
        if let Some(ins) = state.admin_chat_insights.get(cid) {
            if !ins.failed {
                oldest = Some(match oldest {
                    Some(prev) => prev.min(ins.fetched_at_utc),
                    None => ins.fetched_at_utc,
                });
            }
        }
    }
    if let Some(ts) = oldest {
        let _ = writeln!(
            text,
            "Статистика від: {}",
            ts.with_timezone(&tz).format("%d.%m.%Y %H:%M:%S")
        );
    }
}

fn append_admin_region_statuses(
    text: &mut String,
    state: &BotPersistentState,
    config: &BotRuntimeConfig,
    tz: Tz,
) {
    let mut keys: Vec<&String> = state.source_sync_regions.keys().collect();
    keys.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));

    let mut lines: Vec<String> = Vec::new();
    for region_id in keys {
        let Some(region) = state.source_sync_regions.get(region_id) else {
            continue;
        };
        let display = config.region_display_name(region_id);
        let region_label = sanitize_for_telegram_html(&if display.eq_ignore_ascii_case(region_id) {
            display
        } else {
            format!("{display} ({region_id})")
        });

        if region.is_unavailable {
            let since_text = region
                .unavailable_since_utc
                .map(|s| format!(" з {}", format_admin_timestamp(Some(s), tz)))
                .unwrap_or_default();
            let err_text = region
                .last_error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|e| format!(" — {}", diagnostic_text(Some(e), 100)))
                .unwrap_or_default();
            lines.push(format!(
                "• {region_label}: недоступне{since_text} (підписок: {}){err_text}",
                region.failing_subscription_ids.len()
            ));
        } else if let Some(note) = region
            .last_status_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let at_text = region
                .last_status_at_utc
                .map(|at| format!(", оновлено: {}", format_admin_timestamp(Some(at), tz)))
                .unwrap_or_default();
            lines.push(format!(
                "• {region_label}: {} (підписок: {}{at_text})",
                diagnostic_text(Some(note), 100),
                region.last_status_subscription_count
            ));
        }
    }

    if !lines.is_empty() {
        text.push_str("Стан джерел по регіонах:\n");
        for line in lines {
            let _ = writeln!(text, "{line}");
        }
    }
}

fn max_opt_datetime(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (a, b) {
        (Some(l), Some(r)) => Some(l.max(r)),
        (Some(l), None) => Some(l),
        (None, Some(r)) => Some(r),
        (None, None) => None,
    }
}

fn normalize_telegram_username(username: Option<&str>) -> Option<String> {
    let trimmed = username?.trim().trim_start_matches('@').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn try_build_public_telegram_link(username: Option<&str>) -> Option<String> {
    let normalized = normalize_telegram_username(username)?;
    Some(format!("https://t.me/{normalized}"))
}

fn normalize_chat_type(chat_type: Option<&str>) -> String {
    chat_type.unwrap_or("").trim().to_ascii_lowercase()
}

fn parse_numeric_private_chat_id(chat_id: &str) -> Option<i64> {
    chat_id.trim().parse::<i64>().ok().filter(|&id| id > 0)
}

fn infer_chat_type_from_id(chat_id: &str) -> &'static str {
    if chat_id.trim().starts_with("-100") {
        "channel"
    } else if chat_id.trim().starts_with('-') {
        "group"
    } else {
        "private"
    }
}

fn is_private_chat_type(chat_type: &str) -> bool {
    chat_type.eq_ignore_ascii_case("private")
}

fn is_channel_chat_type(chat_type: &str) -> bool {
    chat_type.eq_ignore_ascii_case("channel")
}

fn is_group_like_chat_type(chat_type: &str) -> bool {
    matches!(
        chat_type.to_ascii_lowercase().as_str(),
        "supergroup" | "group" | "private_group" | "private_supergroup"
    )
}
