//! Owner-only schedule and connection health views. Publishing requires a matching preview.
use std::{cell::RefCell, rc::Rc};

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use dtek_core::display::{
    ScheduleCaptionBuilder, ScheduleChangeTimeSnapshot, ScheduleNotificationTimeHelper,
    SubscriptionDisplayLabel,
};
use dtek_core::models::{ChannelSubscriptionState, DayMessageState, DtekDataApiRegionSchedule};
use dtek_core::regions::source_id_for_region;
use serde_json::json;

use super::helpers::{
    build_manage_chat_display_name, data_api_address_matches, find_owned_subscription_by_selector,
    format_epoch_dd_mm_yyyy, is_chat_with_bot_subscription, manage_config_fingerprint_for_sub,
    owned_subscriptions_sorted, publication_button_hint, resolve_subscription_group_text_for_ui,
    try_build_topic_display_text, try_resolve_manage_schedule_day_preview, usable_day,
    uses_data_api, MANAGE_LIST_PAGE_SIZE,
};
use super::navigation::{has_saved_addresses_screen, show_navigation_screen};
use crate::error::BotResult;
use crate::labels::{
    button_text_length, fit_address_button_label, fit_button_label, fit_button_label_keeping_end,
    fit_chat_button_label, BUTTON_LABEL_MAX_LENGTH,
};
use crate::outage_text::{
    build_manual_group_label, is_obsolete_group_error, is_source_sync_error,
    try_extract_group_number,
};
use crate::parsing::{
    build_manage_target_payload, compact_manage_selector, sanitize_for_telegram_html,
    try_parse_manage_target_payload, MAIN_MENU_ADD_BUTTON, MAIN_MENU_GROUP_BUTTON,
    MAIN_MENU_ISSUES_BUTTON, MAIN_MENU_SAVED_BUTTON, MANAGE_CONFIGURE_BUTTON,
};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton};
use crate::publication::{public_address_label, read_house_outage_observation};
use crate::state::{
    merge_quiet_hours, BotRuntimeState, MISSING_TELEGRAM_CHAT_PAUSE_ERROR,
    TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR,
};

pub(super) fn access_issue(sub: &ChannelSubscriptionState) -> bool {
    matches!(
        sub.last_sync_error.as_deref(),
        Some(TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR | MISSING_TELEGRAM_CHAT_PAUSE_ERROR)
    )
}

pub(super) fn issue_for(sub: &ChannelSubscriptionState) -> Option<&'static str> {
    let error = sub
        .last_sync_error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if access_issue(sub) && sub.enabled {
        Some("Перевіряю доступ до чату й актуальний графік.")
    } else if error == Some(MISSING_TELEGRAM_CHAT_PAUSE_ERROR) {
        Some("Telegram не знаходить чат. Перевірте доступ або підключіть інший чат.")
    } else if error == Some(TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR) {
        Some("Боту потрібне право публікувати. Поверніть його в чаті й відновіть надсилання або підключіть інший чат.")
    } else if !sub.enabled {
        None
    } else if sub.line_selection_needs_confirmation {
        Some("Підтвердьте лінію живлення в налаштуваннях графіка.")
    } else if is_obsolete_group_error(error) {
        Some("Група відсутня в оновленому графіку. Виберіть іншу групу.")
    } else if let Some(notice) = error.and_then(crate::outage_text::publication_error_notice) {
        Some(notice)
    } else if is_source_sync_error(error)
        || error.is_some_and(|e| e.ends_with("API returned an empty active schedule list."))
    {
        Some("Джерело тимчасово недоступне. Перевіряю автоматично.")
    } else {
        error.map(|_| "Остання перевірка завершилася помилкою. Перевірте підключення.")
    }
}

pub(super) fn quiet_hours_label(state: &BotRuntimeState, chat_id: &str) -> Option<String> {
    let mut hours = [false; 24];
    for sub in state
        .persistent
        .subscriptions
        .values()
        .filter(|sub| sub.enabled && sub.channel_chat_id.trim() == chat_id.trim())
    {
        if let Some(pa) = sub
            .post_appearance_settings
            .as_ref()
            .filter(|s| s.quiet_hours_enabled)
        {
            merge_quiet_hours(&mut hours, pa);
        }
    }
    if hours.iter().all(|q| *q) {
        return Some("цілодобово".to_string());
    }
    let windows = (0..24)
        .filter(|&h| hours[h] && !hours[(h + 23) % 24])
        .map(|h| {
            let end = ((h + 1)..=h + 24).find(|i| !hours[i % 24]).unwrap_or(h) % 24;
            format!("{h:02}:00–{end:02}:00")
        })
        .collect::<Vec<_>>();
    (!windows.is_empty()).then(|| windows.join(", "))
}

fn is_qualified(sub: &ChannelSubscriptionState, day: &DayMessageState) -> bool {
    let summary = day.schedule_slots_summary.trim();
    summary.starts_with("неповний графік")
        || summary.starts_with("довідковий графік")
        || sub
            .group_label
            .as_deref()
            .is_some_and(|g| g.ends_with(ScheduleCaptionBuilder::REFERENCE_GROUP_SUFFIX))
}

fn group_only_parts(sub: &ChannelSubscriptionState) -> Option<(&str, String)> {
    if !sub.is_group_only() {
        return None;
    }
    let number = try_extract_group_number(sub.manual_group_key.as_deref())?;
    let region = overview_address(sub);
    (!region.is_empty() && region != sub.address_label).then_some((region, number))
}

/// Owner views show the group on its own line, independently of post aliases.
pub(super) fn overview_address(sub: &ChannelSubscriptionState) -> &str {
    crate::publication::flow::owner_location(sub)
}

pub(super) fn day_send_text(
    sub: &ChannelSubscriptionState,
    day: &DayMessageState,
    tz: Tz,
) -> String {
    let mut text = format!("📅 {}", format_epoch_dd_mm_yyyy(day.day_epoch, tz));
    let address = public_address_label(sub);
    let address = SubscriptionDisplayLabel::without_repeated_group(
        &address,
        &build_manual_group_label(sub.manual_group_key.as_deref().unwrap_or_default()),
        sub.is_group_only(),
        sub.post_appearance_settings.as_ref(),
    );
    let has_alias = sub
        .post_appearance_settings
        .as_ref()
        .and_then(|settings| settings.custom_address_text.as_deref())
        .is_some_and(|alias| !alias.trim().is_empty());
    let address = if sub.is_all_groups_subscription && !address.is_empty() && !has_alias {
        overview_address(sub)
    } else {
        address
    };
    if !address.is_empty() {
        text.push_str(&format!("\n🏠 {}", sanitize_for_telegram_html(address)));
    }
    let group = resolve_subscription_group_text_for_ui(sub, "невідома");
    text.push_str(&format!(
        "\n🔌 {}\n{}",
        sanitize_for_telegram_html(&group),
        sanitize_for_telegram_html(day.schedule_slots_summary.trim())
    ));
    text
}

pub(super) fn day_send_callback(
    sub: &ChannelSubscriptionState,
    day: &DayMessageState,
    page: i32,
    tz: Tz,
    now: DateTime<Utc>,
) -> Option<String> {
    let today = now.with_timezone(&tz).date_naive();
    let date = DateTime::from_timestamp(day.day_epoch, 0)?
        .with_timezone(&tz)
        .date_naive();
    if !sub.enabled
        || issue_for(sub).is_some()
        || !usable_day(sub, day)
        || is_qualified(sub, day)
        || sub.channel_chat_id.trim().parse::<i64>().ok()? >= 0
        || (date != today && Some(date) != today.succ_opt())
    {
        return None;
    }
    // The configuration fingerprint binds the owner, exact chat, topic, address and line.
    // Also bind the rendered body, publication revision and previous manual send.
    let revision = json!([
        "send-day-v2",
        day.day_epoch,
        day.message_id,
        day.manual_reply_message_id,
        day.content_hash,
        day.caption_hash,
        day.published_group_key,
        day.updated_at_utc,
        day_send_text(sub, day, tz)
    ]);
    let version = manage_config_fingerprint_for_sub(sub, &revision.to_string());
    let data = format!(
        "manage:send_day:{}|{}|{page}|{version}",
        compact_manage_selector(&sub.subscription_id),
        day.day_epoch
    );
    (data.len() <= 64).then_some(data)
}

fn next_planned_start(
    slots: &str,
    day_epoch: i64,
    now: DateTime<Utc>,
    tz: Tz,
) -> Option<DateTime<Utc>> {
    let snapshot = ScheduleChangeTimeSnapshot {
        day_epoch,
        current_schedule_slots_summary: Some(slots.to_string()),
    };
    ScheduleNotificationTimeHelper::resolve_nearest_outage_start(&[snapshot], now, tz)
}

/// The end of a daily slice at 24:00 does not establish when the outage ends.
fn confirmed_end(
    sub: &ChannelSubscriptionState,
    now: DateTime<Utc>,
    tz: Tz,
    end: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let date = end.with_timezone(&tz).date_naive();
    if date == now.with_timezone(&tz).date_naive() {
        return Some(end);
    }
    let tomorrow = try_resolve_manage_schedule_day_preview(sub, "tomorrow", tz, now).0?;
    if is_qualified(sub, &tomorrow) {
        return None;
    }
    let summary = tomorrow.schedule_slots_summary.trim();
    if summary == "відключень за графіком не очікується" {
        return Some(end);
    }
    // A possible outage at midnight is not a confirmed continuation or a confirmed gap.
    let mut sections = summary.split(';').map(str::trim);
    let slots = sections.next()?;
    let start = next_planned_start(slots, tomorrow.day_epoch, end, tz)?;
    // Validate the entire planned section, even when the first interval starts later.
    let until =
        ScheduleNotificationTimeHelper::active_outage_end(slots, tomorrow.day_epoch, start, tz)?;
    if start > end {
        return (!sections.any(|s| s.starts_with("можливі: 00:00-"))).then_some(end);
    }
    (until.with_timezone(&tz).date_naive() == date).then_some(until)
}

fn today_text(sub: &ChannelSubscriptionState, now: DateTime<Utc>, tz: Tz) -> String {
    let date = now.with_timezone(&tz).format("%d.%m");
    let mut text = format!(
        "📅 <b>Мій графік · {date}</b>\n🏠 {}\n🔌 {}\n",
        sanitize_for_telegram_html(overview_address(sub)),
        sanitize_for_telegram_html(&resolve_subscription_group_text_for_ui(sub, "невідома"))
    );
    if let Some(issue) = issue_for(sub) {
        text.push_str(&format!("\n⚠️ {issue}"));
        return text;
    }
    if !sub.enabled {
        text.push_str("\nНадсилання на паузі. Виберіть «Налаштувати» → «Відновити».");
        return text;
    }
    let (day, _) = try_resolve_manage_schedule_day_preview(sub, "today", tz, now);
    let Some(day) = day else {
        text.push_str("\nПідтвердженого графіка на сьогодні поки немає.");
        return text;
    };
    let summary = day.schedule_slots_summary.trim();
    if is_qualified(sub, &day) {
        text.push_str(&format!(
            "\n⚠️ Дані не повністю підтверджено.\n{}",
            sanitize_for_telegram_html(summary)
        ));
        return text;
    }
    let planned = summary
        .split(';')
        .map(str::trim)
        .find(|s| s.starts_with("відключення:"));
    if let Some(end) = planned.and_then(|slots| {
        ScheduleNotificationTimeHelper::active_outage_end(slots, day.day_epoch, now, tz)
    }) {
        if let Some(until) = confirmed_end(sub, now, tz, end) {
            let tomorrow = if until > end { " завтра" } else { "" };
            text.push_str(&format!(
                "\nЗа графіком відключення триває до <b>{}</b>{tomorrow}.\n",
                until.with_timezone(&tz).format("%H:%M")
            ));
        } else {
            text.push_str("\nЗа графіком відключення триває. Час завершення ще не підтверджено.\n");
        }
    } else if let Some(slots) = planned {
        if let Some(start) = next_planned_start(slots, day.day_epoch, now, tz) {
            text.push_str(&format!(
                "\nНайближче планове відключення о <b>{}</b>.\n",
                start.with_timezone(&tz).format("%H:%M")
            ));
        }
    }
    text.push_str(&format!(
        "\nЗа опублікованим графіком\n{}",
        sanitize_for_telegram_html(summary)
    ));
    if day.updated_at_utc.timestamp() > 0 && day.updated_at_utc <= now {
        text.push_str(&format!(
            "\n\nБот оновив допис {}.",
            day.updated_at_utc
                .with_timezone(&tz)
                .format("%d.%m о %H:%M")
        ));
    }
    text
}

fn last_publication(sub: &ChannelSubscriptionState, now: DateTime<Utc>, tz: Tz) -> Option<String> {
    let day = sub
        .day_messages
        .values()
        .filter(|day| {
            usable_day(sub, day) && day.updated_at_utc <= now && day.updated_at_utc.timestamp() > 0
        })
        .max_by_key(|day| day.updated_at_utc)?;
    Some(format!(
        "Останній збережений допис — {}.",
        day.updated_at_utc
            .with_timezone(&tz)
            .format("%d.%m о %H:%M")
    ))
}

fn add_source_and_history(
    text: &mut String,
    sub: &ChannelSubscriptionState,
    source: Option<&DtekDataApiRegionSchedule>,
    now: DateTime<Utc>,
    tz: Tz,
) -> bool {
    let origin = source.and_then(|s| s.schedule_source.as_ref());
    text.push('\n');
    let checked = origin
        .and_then(|s| s.checked_at.as_deref())
        .or_else(|| source.and_then(|s| s.last_checked_at.as_deref()))
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .filter(|at| at.timestamp() > 0 && *at <= now);
    if let Some(time) = checked {
        text.push_str(&format!(
            "\nДжерело перевірено {}.",
            time.with_timezone(&tz).format("%d.%m о %H:%M")
        ));
    } else {
        text.push_str("\nЧас перевірки джерела недоступний.");
    }
    if is_source_sync_error(sub.last_sync_error.as_deref()) {
        if let Some(last) = last_publication(sub, now, tz) {
            text.push_str(&format!("\n{last}"));
        }
    }
    let latest = sub
        .change_history
        .iter()
        .filter(|item| {
            item.timestamp_utc <= now
                && item.timestamp_utc >= now - chrono::Duration::hours(24)
                && (item.group_changed || item.schedule_changed)
                && !item.summary.trim().is_empty()
        })
        .max_by_key(|item| item.timestamp_utc);
    if let Some(item) = latest {
        let summary = super::helpers::truncate_text_for_message(item.summary.trim(), 340);
        text.push_str(&format!(
            "\n\nОстання зміна · {}\n{}",
            item.timestamp_utc
                .with_timezone(&tz)
                .format("%d.%m о %H:%M"),
            sanitize_for_telegram_html(&summary)
        ));
    }
    latest.is_some()
}

async fn schedule_source(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    sub: &ChannelSubscriptionState,
) -> Option<DtekDataApiRegionSchedule> {
    if !sub.enabled || !uses_data_api(ports, config, &sub.region_id) {
        return None;
    }
    let id = source_id_for_region(&sub.region_id)?;
    let api = ports.data_api.as_ref()?;
    let row = tokio::time::timeout(std::time::Duration::from_secs(2), api.get_region(id))
        .await
        .ok()?
        .ok()?;
    (row.source_id == id).then_some(row)
}

async fn operator_notice(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    sub: &ChannelSubscriptionState,
) -> Option<String> {
    if !sub.enabled || !uses_data_api(ports, config, &sub.region_id) {
        return None;
    }
    let id = state
        .borrow()
        .data_api_saved_bindings
        .get(&sub.subscription_id)?
        .user_subscription_id;
    let api = ports.data_api.as_ref()?;
    let row = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        api.get_subscription_fresh(sub.owner_user_id, id),
    )
    .await
    .ok()?
    .ok()?;
    if row.is_stale || !row.enabled || row.id != id || !data_api_address_matches(sub, &row) {
        return None;
    }
    let outage = read_house_outage_observation(&row)?;
    if !outage.reported {
        return None;
    }
    let mut text = String::from("\n\n⚠️ Оператор повідомляє про відключення за адресою.");
    if let Some(estimate) = crate::outage_text::current_estimate(&row, Utc::now()) {
        text.push_str(&format!(
            "\nОрієнтовне відновлення за даними оператора — {}.",
            sanitize_for_telegram_html(&estimate)
        ));
    } else {
        text.push_str("\nАктуального прогнозу відновлення поки немає.");
    }
    Some(text)
}

/// Put the address first. Omit the repeated destination when all graphs go to this bot.
fn schedule_choice(sub: &ChannelSubscriptionState, owned: &[ChannelSubscriptionState]) -> String {
    let status = if issue_for(sub).is_some() {
        "⚠️ "
    } else if !sub.enabled {
        "⏸ "
    } else {
        ""
    };
    let hint = publication_button_hint(sub, owned);
    let mut suffix = String::new();
    if !hint.is_empty() {
        suffix.push_str(" · ");
        suffix.push_str(&fit_button_label_keeping_end(Some(&hint), 8));
    }
    let personal = is_chat_with_bot_subscription(sub);
    let chat = if personal {
        if owned.iter().all(is_chat_with_bot_subscription) {
            ""
        } else {
            "мені"
        }
        .to_string()
    } else {
        let topic = try_build_topic_display_text(sub);
        let chat_budget = BUTTON_LABEL_MAX_LENGTH
            .saturating_sub(button_text_length(status) + button_text_length(&suffix) + 3 + 8)
            .min(11);
        let chat = fit_chat_button_label(
            Some(&build_manage_chat_display_name(sub)),
            topic.as_deref(),
            11,
        );
        if topic.is_some() {
            fit_button_label_keeping_end(Some(&chat), chat_budget)
        } else {
            fit_button_label(Some(&chat), chat_budget)
        }
    };
    if !chat.is_empty() {
        suffix.push_str(&format!(" → {chat}"));
    }
    let budget = BUTTON_LABEL_MAX_LENGTH
        .saturating_sub(button_text_length(&suffix) + button_text_length(status))
        .max(8);
    let address = if let Some((region, number)) = group_only_parts(sub) {
        let short = region
            .strip_suffix(" обл.")
            .or_else(|| region.strip_suffix(" область"))
            .unwrap_or(region);
        let group = format!(" · {number}");
        let region_budget = budget.saturating_sub(button_text_length(&group));
        format!("{}{group}", fit_button_label(Some(short), region_budget))
    } else if sub.street.trim().is_empty() && sub.house.trim().is_empty() {
        fit_button_label_keeping_end(Some(&sub.address_label), budget)
    } else {
        fit_address_button_label(
            sub.street.trim().is_empty().then_some(sub.city.as_str()),
            Some(&sub.street),
            Some(&sub.house),
            budget,
        )
    };
    format!("{status}{address}{suffix}")
}

pub(super) async fn render_overview(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    edit: Option<i32>,
    action: &str,
    payload: &str,
) -> BotResult<()> {
    let issues = action == "issues";
    let mut owned = owned_subscriptions_sorted(&state.borrow(), user_id);
    // Keep destinations for the same address together, with a stable chat/id tie-break.
    owned.sort_by(|a, b| a.address_label.cmp(&b.address_label));
    if issues {
        owned.retain(|s| issue_for(s).is_some());
    }
    let (selected, requested_page) = if action == "schedule" {
        let (selector, page) = try_parse_manage_target_payload(payload).unwrap_or_default();
        (
            find_owned_subscription_by_selector(&state.borrow(), user_id, &selector),
            page,
        )
    } else {
        (None, payload.parse::<i32>().unwrap_or_default())
    };
    let limit = MANAGE_LIST_PAGE_SIZE.min(6);
    let last_page = owned.len().saturating_sub(1) / limit;
    let page = selected
        .as_ref()
        .and_then(|sub| {
            owned
                .iter()
                .position(|s| s.subscription_id == sub.subscription_id)
        })
        .map_or_else(
            || (requested_page.max(0) as usize).min(last_page),
            |index| index / limit,
        );
    let mut rows = Vec::new();
    let mut text;
    if owned.is_empty() {
        text = if issues {
            "Усі графіки в порядку."
        } else {
            "Графіків поки немає. Виберіть адресу або групу відключень."
        }
        .to_string();
        if !issues {
            rows.push(vec![InlineButton::callback(
                MAIN_MENU_ADD_BUTTON,
                "manage:add:0",
            )]);
            rows.push(vec![InlineButton::callback(
                MAIN_MENU_GROUP_BUTTON,
                "manage:known_group:0",
            )]);
            if has_saved_addresses_screen(&state.borrow(), ports, config) {
                rows.push(vec![InlineButton::callback(
                    MAIN_MENU_SAVED_BUTTON,
                    "shared:list:0",
                )]);
            }
        }
    } else if let Some(sub) = selected.as_ref().or_else(|| {
        owned
            .first()
            .filter(|_| action == "schedules" && owned.len() == 1)
    }) {
        let tz = config.time_zone();
        let now = Utc::now();
        let (source, operator) = tokio::join!(
            schedule_source(ports, config, sub),
            operator_notice(state, ports, config, sub)
        );
        let stale = source.as_ref().is_some_and(|row| {
            row.is_stale
                || row
                    .schedule_source
                    .as_ref()
                    .is_some_and(|source| source.confirmed == Some(false))
        });
        text = if stale && issue_for(sub).is_none() {
            format!("📅 <b>Мій графік</b>\n🏠 {}\n\n⚠️ Оператор ще не підтвердив актуальність графіка. Перевіряю автоматично.", sanitize_for_telegram_html(&sub.address_label))
        } else {
            today_text(sub, now, tz)
        };
        if !is_chat_with_bot_subscription(sub) {
            let mut recipient = build_manage_chat_display_name(sub);
            if let Some(topic) = try_build_topic_display_text(sub) {
                recipient.push_str(&format!(" / {topic}"));
            }
            text.push_str(&format!(
                "\n\n💬 {}",
                sanitize_for_telegram_html(&recipient)
            ));
        }
        if let Some(notice) = operator {
            text.push_str(&notice);
        }
        let target = build_manage_target_payload(&sub.subscription_id, page as i32);
        let has_history = add_source_and_history(&mut text, sub, source.as_ref(), now, tz);
        let sel = compact_manage_selector(&sub.subscription_id);
        if !stale
            && issue_for(sub).is_none()
            && sub.enabled
            && try_resolve_manage_schedule_day_preview(sub, "tomorrow", tz, now)
                .0
                .is_some()
        {
            rows.push(vec![InlineButton::callback(
                "📆 Графік на завтра",
                format!("manage:show_day:{sel}|tomorrow|{page}"),
            )]);
        }
        if has_history {
            rows.push(vec![InlineButton::callback(
                "🕓 Історія змін",
                format!("manage:history:{target}"),
            )]);
        }
        rows.push(vec![InlineButton::callback(
            MANAGE_CONFIGURE_BUTTON,
            format!("manage:open:{target}"),
        )]);
        if owned.len() > 1 {
            rows.push(vec![InlineButton::callback(
                "⬅️ Мої графіки",
                format!("manage:schedules:{page}"),
            )]);
        }
    } else {
        text = if issues {
            MAIN_MENU_ISSUES_BUTTON
        } else {
            "📅 Мої графіки\nВиберіть графік, щоб переглянути або налаштувати його."
        }
        .to_owned();
        if action == "schedule" {
            text = "Цей графік уже недоступний. Виберіть інший.".to_owned();
        }
        if last_page > 0 {
            text.push_str(&format!("\nСторінка {} з {}", page + 1, last_page + 1));
        }
        let mode = if issues { "open" } else { "schedule" };
        for (index, sub) in owned.iter().skip(page * limit).take(limit).enumerate() {
            let label = schedule_choice(sub, &owned);
            if let Some(issue) = issue_for(sub).filter(|_| issues) {
                text.push_str(&format!(
                    "\n\n{}. {}\n{issue}",
                    index + 1,
                    sanitize_for_telegram_html(&label)
                ));
                if is_source_sync_error(sub.last_sync_error.as_deref()) {
                    if let Some(last) = last_publication(sub, Utc::now(), config.time_zone()) {
                        text.push_str(&format!("\n{last}"));
                    }
                }
            }
            let target = build_manage_target_payload(&sub.subscription_id, page as i32);
            rows.push(vec![InlineButton::callback(
                if issues {
                    format!("{}. {label}", index + 1)
                } else {
                    label
                },
                format!("manage:{mode}:{target}"),
            )]);
        }
        let list = if issues { "issues" } else { "schedules" };
        let mut nav = Vec::new();
        for (other, title) in [
            (page.checked_sub(1), "⬅️ Попередня"),
            (Some(page + 1), "Далі ➡️"),
        ] {
            if let Some(p) = other.filter(|p| *p <= last_page) {
                nav.push(InlineButton::callback(title, format!("manage:{list}:{p}")));
            }
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
        if !issues && last_page > 0 && owned.iter().any(|sub| issue_for(sub).is_some()) {
            rows.push(vec![InlineButton::callback(
                MAIN_MENU_ISSUES_BUTTON,
                "manage:issues:0",
            )]);
        }
    }
    if issues {
        rows.push(vec![InlineButton::callback("⬅️ Ще", "manage:settings:0")]);
    }
    rows.push(vec![InlineButton::callback(
        "🏠 Головне меню",
        "manage:menu:0",
    )]);
    show_navigation_screen(state, ports, config, user_id, user_id, edit, &text, &rows).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use dtek_core::time::{local_day_epoch, KYIV_TZ};

    #[test]
    fn source_check_displays_local_time_without_a_zone_label() {
        let source = DtekDataApiRegionSchedule {
            last_checked_at: Some("2026-12-12T20:13:00Z".to_string()),
            ..Default::default()
        };
        let mut text = String::new();
        add_source_and_history(
            &mut text,
            &ChannelSubscriptionState::default(),
            Some(&source),
            Utc.with_ymd_and_hms(2026, 12, 12, 20, 15, 0).unwrap(),
            KYIV_TZ,
        );
        assert!(
            text.ends_with("Джерело перевірено 12.12 о 22:13."),
            "{text}"
        );
    }

    #[test]
    fn day_previews_require_a_completed_publication_for_the_selected_group() {
        let local = KYIV_TZ.with_ymd_and_hms(2026, 12, 31, 23, 30, 0).unwrap();
        let now = local.with_timezone(&Utc);
        let mut sub = ChannelSubscriptionState {
            group_key: Some("GPV1.1".into()),
            manual_group_key: Some("GPV4.1".into()),
            ..Default::default()
        };
        let epoch = local_day_epoch(local.date_naive(), KYIV_TZ);
        let day = DayMessageState {
            day_epoch: epoch,
            message_id: 42,
            published_group_key: "GPV4.1".into(),
            schedule_slots_summary: "відключень за графіком не очікується".into(),
            ..Default::default()
        };
        let available = |sub: &mut ChannelSubscriptionState, day: DayMessageState| {
            sub.day_messages.insert(epoch.to_string(), day);
            try_resolve_manage_schedule_day_preview(sub, "today", KYIV_TZ, now)
                .0
                .is_some()
        };
        assert!(available(&mut sub, day.clone()));
        for invalid in [
            DayMessageState {
                pending_publish_operation_key: Some("pending".into()),
                ..day.clone()
            },
            DayMessageState {
                published_group_key: "GPV1.1".into(),
                ..day.clone()
            },
            DayMessageState {
                schedule_slots_summary: "дані графіка недоступні".into(),
                ..day.clone()
            },
        ] {
            assert!(!available(&mut sub, invalid));
        }
        sub.is_all_groups_subscription = true;
        sub.manual_group_key = None;
        sub.group_key = None;
        let regional = DayMessageState {
            published_group_key: String::new(),
            ..day
        };
        assert!(available(&mut sub, regional));
    }

    #[test]
    fn overview_only_joins_confirmed_consecutive_planned_intervals() {
        let local = KYIV_TZ.with_ymd_and_hms(2026, 12, 31, 23, 30, 0).unwrap();
        let now = local.with_timezone(&Utc);
        let today = local_day_epoch(local.date_naive(), KYIV_TZ);
        let tomorrow = local_day_epoch(local.date_naive().succ_opt().unwrap(), KYIV_TZ);
        let mut sub = ChannelSubscriptionState {
            enabled: true,
            group_key: Some("GPV18.1".into()),
            ..Default::default()
        };
        let day = DayMessageState {
            day_epoch: today,
            message_id: 42,
            published_group_key: "GPV18.1".into(),
            schedule_slots_summary: "відключення: 22:00-24:00".into(),
            ..Default::default()
        };
        sub.day_messages.insert(today.to_string(), day.clone());
        let unknown = "Час завершення ще не підтверджено";
        assert!(today_text(&sub, now, KYIV_TZ).contains(unknown));
        let continued = "відключення: 00:00-03:30, 06:00-07:00; можливі: 12:00-13:00";
        for (summary, expected) in [
            (continued, "триває до <b>03:30</b> завтра"),
            ("відключення: 01:00-03:30", "триває до <b>00:00</b>"),
            (
                "відключень за графіком не очікується",
                "триває до <b>00:00</b>",
            ),
            ("можливі: 00:00-03:30", unknown),
            ("відключення: 01:00-03:30; можливі: 00:00-01:00", unknown),
            ("неповний графік; відключення: 00:00-03:30", unknown),
            ("довідковий графік; відключення: 00:00-03:30", unknown),
            ("відключення: 00:00-24:00", unknown),
            ("відключення: 00:00-29:00", unknown),
            ("дані графіка недоступні", unknown),
        ] {
            sub.day_messages.insert(
                tomorrow.to_string(),
                DayMessageState {
                    day_epoch: tomorrow,
                    message_id: 43,
                    schedule_slots_summary: summary.into(),
                    ..day.clone()
                },
            );
            let text = today_text(&sub, now, KYIV_TZ);
            assert!(text.contains(expected), "{summary}: {text}");
            if expected == unknown {
                assert!(!text.contains("триває до"), "{text}");
            }
        }
        let other = DayMessageState {
            day_epoch: tomorrow,
            message_id: 43,
            schedule_slots_summary: continued.into(),
            published_group_key: "GPV18.2".into(),
            ..day
        };
        sub.day_messages.insert(tomorrow.to_string(), other.clone());
        assert!(today_text(&sub, now, KYIV_TZ).contains(unknown));
        sub.day_messages.insert(
            tomorrow.to_string(),
            DayMessageState {
                published_group_key: "GPV18.1".into(),
                pending_publish_operation_key: Some("pending".into()),
                ..other
            },
        );
        assert!(today_text(&sub, now, KYIV_TZ).contains(unknown));
    }

    #[test]
    fn regional_cards_show_the_scope_once_and_keep_the_standalone_label() {
        let sub = ChannelSubscriptionState {
            address_label: "м. Київ, всі групи".into(),
            is_all_groups_subscription: true,
            ..Default::default()
        };
        for body in [
            today_text(&sub, Utc::now(), KYIV_TZ),
            day_send_text(&sub, &DayMessageState::default(), KYIV_TZ),
        ] {
            assert_eq!(body.to_lowercase().matches("всі групи").count(), 1);
            assert!(body.contains("м. Київ"));
        }
        assert_eq!(sub.address_label, "м. Київ, всі групи");
    }

    #[test]
    fn schedule_choices_keep_destinations_for_duplicate_connections_and_distinct_lines() {
        let make = |id: &str, chat: &str| ChannelSubscriptionState {
            subscription_id: id.into(),
            owner_user_id: 7,
            channel_chat_id: chat.into(),
            channel_display_name: "Наш канал".into(),
            enabled: true,
            region_id: "kyiv".into(),
            street: "вул. Тестова".into(),
            house: "5".into(),
            selected_line_id: "1".into(),
            group_key: Some("GPV2.1".into()),
            ..Default::default()
        };
        let mut owned = [
            make("a", "7"),
            make("b", "7"),
            make("c", "-9"),
            make("d", "-9"),
        ];
        let labels = owned.each_ref().map(|sub| schedule_choice(sub, &owned));
        for (label, tail) in
            labels
                .iter()
                .zip(["№1 → мені", "№2 → мені", "№1 → Наш канал", "№2 → Наш канал"])
        {
            assert!(label.ends_with(tail), "{label}");
            assert!(button_text_length(label) <= BUTTON_LABEL_MAX_LENGTH);
        }
        owned[3].selected_line_id = "2".into();
        for sub in &owned[2..] {
            let label = schedule_choice(sub, &owned);
            assert!(
                label.contains(&format!("лінія {} → Наш", sub.selected_line_id)),
                "{label}"
            );
            assert!(button_text_length(&label) <= BUTTON_LABEL_MAX_LENGTH);
        }
        let cleaned = [owned[0].clone(), owned[2].clone()];
        assert!(schedule_choice(&cleaned[0], &cleaned).ends_with("5 → мені"));
        assert!(schedule_choice(&cleaned[1], &cleaned).ends_with("5 → Наш канал"));
        owned[3].selected_line_id = "1".into();
        owned[3].message_thread_id = Some(42);
        assert!(!schedule_choice(&owned[2], &owned).contains('№'));
        assert!(schedule_choice(&owned[3], &owned).contains("42"));
    }

    #[test]
    fn only_generated_group_addresses_are_shortened_on_cards_and_choices() {
        let mut sub = ChannelSubscriptionState {
            enabled: true,
            owner_user_id: 7,
            channel_chat_id: "7".into(),
            address_label: "Дніпропетровська обл., Група 18.1".into(),
            manual_group_key: Some("GPV18.1".into()),
            ..Default::default()
        };
        let choice = |s: &ChannelSubscriptionState| schedule_choice(s, std::slice::from_ref(s));
        assert_eq!(choice(&sub), "Дніпропетровська · 18.1");
        let other = ChannelSubscriptionState {
            channel_chat_id: "-1009".into(),
            ..sub.clone()
        };
        let mixed = schedule_choice(&sub, &[sub.clone(), other]);
        assert!(mixed.ends_with("… · 18.1 → мені"), "{mixed}");
        assert!(button_text_length(&mixed) <= BUTTON_LABEL_MAX_LENGTH);
        let card = today_text(
            &sub,
            Utc.with_ymd_and_hms(2026, 12, 12, 9, 0, 0).unwrap(),
            KYIV_TZ,
        );
        assert_eq!(card.matches("18.1").count(), 1, "{card}");
        assert!(
            card.contains("Дніпропетровська обл.\n🔌 18.1 (вручну)"),
            "{card}"
        );
        let send =
            |s: &ChannelSubscriptionState| day_send_text(s, &DayMessageState::default(), KYIV_TZ);
        assert_eq!(send(&sub).matches("18.1").count(), 1);
        sub.post_appearance_settings = Some(dtek_core::models::PostAppearanceSettings {
            show_address_line: true,
            custom_address_text: Some("Дім, Група 18.1".into()),
            ..Default::default()
        });
        assert!(send(&sub).contains("🏠 Дім, Група 18.1"));
        sub.post_appearance_settings
            .as_mut()
            .unwrap()
            .show_address_line = false;
        assert!(!send(&sub).contains("🏠"));
        sub.address_label = "Дім, Група 18.2".into();
        assert_eq!(choice(&sub), sub.address_label);
        sub.address_label = "Дім, Група 18.1".into();
        sub.house = "5".into();
        assert_eq!(overview_address(&sub), sub.address_label);
    }

    #[test]
    fn overview_distinguishes_planned_from_possible_and_partial_intervals() {
        let local = KYIV_TZ.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap();
        let day_epoch = local_day_epoch(local.date_naive(), KYIV_TZ);
        let now = local.with_timezone(&Utc);
        let show = |summary: &str| {
            let mut sub = ChannelSubscriptionState {
                enabled: true,
                ..Default::default()
            };
            sub.day_messages.insert(
                day_epoch.to_string(),
                DayMessageState {
                    day_epoch,
                    message_id: 42,
                    schedule_slots_summary: summary.to_owned(),
                    ..Default::default()
                },
            );
            today_text(&sub, now, KYIV_TZ)
        };
        let active = show("відключення: 10:00-11:30, 13:00-14:00; можливі: 11:30-12:30");
        assert!(active.contains("триває до <b>11:30</b>"), "{active}");
        let future = show("відключення: 09:00-10:00, 16:00-19:00; можливі: 10:00-12:00");
        assert!(future.contains("відключення о <b>16:00</b>"), "{future}");
        for summary in [
            "можливі: 10:00-12:00",
            "неповний графік; відключення: 10:00-11:00",
        ] {
            let text = show(summary);
            assert!(
                !text.contains("триває до") && !text.contains("Найближче"),
                "{text}"
            );
        }
    }
}
