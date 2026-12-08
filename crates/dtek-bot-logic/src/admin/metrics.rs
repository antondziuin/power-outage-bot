//! Delivery metrics & per-update recipient diagnostics views for `/admin`.
//!
//! Ported from `TelegramChannelOutageBotHostedService.DeliveryMetrics.cs`
//! and `TelegramChannelOutageBotHostedService.DeliveryDiagnostics.cs`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::rc::Rc;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use dtek_core::comparers::ordinal_ignore_case_cmp;
use dtek_core::models::{
    ChannelSubscriptionState, ScheduleDeliveryMetric, ScheduleDeliveryRecipientSnapshot,
};

use crate::admin::{
    diagnostic_text, send_or_edit_inline_keyboard, send_private_text_safe,
    truncate_diagnostic_text, TELEGRAM_TEXT_SAFE_MAX_LEN,
};
use crate::error::BotResult;
use crate::fingerprints::{interactive_sync_target_fingerprint, push_field_str, sha256_upper};
use crate::parsing::{compact_manage_selector, sanitize_for_telegram_html};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton};
use crate::state::BotRuntimeState;

const METRICS_PAGE_SIZE: usize = 5;
const DIAGNOSTICS_PAGE_SIZE: usize = 5;

const DELIVERY_EXPLANATION: &str = "Час від виявлення нових годин до прийняття останнього повідомлення Telegram. Фактичне прочитання клієнтом Telegram не повідомляє.";

/// Appends the compact per-source delivery summary onto the `/admin` users panel.
pub fn append_schedule_delivery_metrics_summary(
    text: &mut String,
    history: &[ScheduleDeliveryMetric],
) {
    text.push_str("\nДоставка оновлень графіків:\n");
    let mut latest_by_source: Vec<&ScheduleDeliveryMetric> = Vec::new();
    for metric in history {
        if !latest_by_source
            .iter()
            .any(|existing| existing.source_key == metric.source_key)
        {
            latest_by_source.push(metric);
        }
    }
    if latest_by_source.is_empty() {
        text.push_str("Ще немає виміряних оновлень. Історія — у «Доставка графіків».\n");
        return;
    }
    for metric in latest_by_source.into_iter().take(8) {
        let _ = writeln!(
            text,
            "• {}: {}; сповіщено: {}/{} підписок; з помилкою: {}; {}",
            sanitize_for_telegram_html(&metric.source_name),
            format_delivery_duration(metric.worst_delivery_milliseconds),
            metric.delivered,
            metric.expected,
            metric.failed,
            delivery_status_label(&metric.status)
        );
    }
}

/// Renders either the source overview (`admin:metrics:sources`) or per-source history
/// (`admin:metrics:<source_key>|<page>`).
pub async fn render_schedule_delivery_metrics(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    payload: &str,
    edit_message_id: Option<i32>,
) -> BotResult<()> {
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let history = ports
        .ops_store
        .load_recent_delivery_metrics(&config.state_db_path(), usize::MAX)
        .await
        .unwrap_or_default();

    let mut text = String::from("📊 Доставка оновлень графіків\n\n");
    let mut rows: Vec<Vec<InlineButton>> = Vec::new();

    let mut parts = payload.splitn(2, '|');
    let first = parts.next().unwrap_or("sources").trim();
    let second = parts.next().unwrap_or("0").trim();

    if first.is_empty() || first.eq_ignore_ascii_case("sources") {
        let _ = writeln!(text, "{DELIVERY_EXPLANATION}\n");
        let mut by_source: BTreeMap<String, Vec<&ScheduleDeliveryMetric>> = BTreeMap::new();
        for metric in &history {
            by_source
                .entry(metric.source_key.clone())
                .or_default()
                .push(metric);
        }

        let mut sources: Vec<(&str, Vec<&ScheduleDeliveryMetric>)> = by_source
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        sources.sort_by(|a, b| {
            let na = a.1.first().map(|m| m.source_name.as_str()).unwrap_or(a.0);
            let nb = b.1.first().map(|m| m.source_name.as_str()).unwrap_or(b.0);
            ordinal_ignore_case_cmp(na, nb)
        });

        if sources.is_empty() {
            text.push_str(
                "Історія з’явиться після виявлення зміни графіка. Перший отриманий графік задає початковий стан.\n",
            );
        }

        for (source_key, group) in sources {
            let Some(latest) = group.first() else {
                continue;
            };
            let worst_completed = group
                .iter()
                .filter(|m| m.is_complete())
                .filter_map(|m| m.worst_delivery_milliseconds)
                .fold(None::<f64>, |acc, v| {
                    Some(acc.map_or(v, |prev| prev.max(v)))
                });

            let _ = writeln!(
                text,
                "• {}: останнє {} — {}",
                sanitize_for_telegram_html(&latest.source_name),
                format_delivery_duration(latest.worst_delivery_milliseconds),
                delivery_status_label(&latest.status)
            );
            let _ = writeln!(
                text,
                "  Підписок: {}; сповіщено: {}; з помилкою: {}",
                latest.expected, latest.delivered, latest.failed
            );
            if let Some(worst) = worst_completed {
                let _ = writeln!(
                    text,
                    "  Найгірший завершений: {}",
                    format_delivery_duration(Some(worst))
                );
            }
            rows.push(vec![InlineButton::callback(
                latest.source_name.clone(),
                format!("admin:metrics:{}|0", compact_manage_selector(source_key)),
            )]);
        }
        rows.push(vec![InlineButton::callback(
            "🔄 Оновити",
            "admin:metrics:sources",
        )]);
    } else {
        let metrics: Vec<&ScheduleDeliveryMetric> = history
            .iter()
            .filter(|m| m.source_key == first || compact_manage_selector(&m.source_key) == first)
            .collect();
        let requested_page = second.parse::<i32>().unwrap_or(0).max(0) as usize;
        let pages = metrics.len().div_ceil(METRICS_PAGE_SIZE).max(1);
        let page = requested_page.min(pages - 1);
        let source_name = metrics
            .first()
            .map(|m| m.source_name.as_str())
            .unwrap_or(first);
        let source_selector = metrics
            .first()
            .map(|m| compact_manage_selector(&m.source_key))
            .unwrap_or_else(|| compact_manage_selector(first));

        let _ = writeln!(text, "{}", sanitize_for_telegram_html(source_name));
        let _ = writeln!(text, "{DELIVERY_EXPLANATION}");
        let _ = writeln!(
            text,
            "Зберігаємо 100 останніх оновлень постачальника. Сторінка {}/{pages}\n",
            page + 1
        );
        text.push_str("Блокування бота виключає адресу з поточного підрахунку.\n\n");

        let tz = config.time_zone();
        let start = page * METRICS_PAGE_SIZE;
        for metric in metrics.iter().skip(start).take(METRICS_PAGE_SIZE) {
            let detected_local = metric.detected_at_utc.with_timezone(&tz);
            let _ = writeln!(
                text,
                "{} — {}",
                detected_local.format("%d.%m.%Y %H:%M:%S"),
                delivery_status_label(&metric.status)
            );
            let _ = writeln!(
                text,
                "Остання доставка: {}; перша: {}",
                format_delivery_duration(metric.worst_delivery_milliseconds),
                format_delivery_duration(metric.first_delivery_milliseconds)
            );
            if let Some(queue_wait) = metric.worst_queue_wait_milliseconds {
                let _ = writeln!(
                    text,
                    "До першої спроби (найгірше): {}",
                    format_delivery_duration(Some(queue_wait))
                );
            }
            let _ = writeln!(
                text,
                "Підписок: {}; сповіщено: {}; з помилкою: {}",
                metric.expected, metric.delivered, metric.failed
            );
            let waiting_without_error = (metric.remaining() - metric.failed).max(0);
            let _ = writeln!(
                text,
                "Без змін: {}; чекають без помилки: {waiting_without_error}; пропущено: {}; виключено (блокування): {}",
                metric.unchanged, metric.superseded, metric.excluded
            );
            if let Some(stamp) = metric.source_updated_at_utc {
                let _ = writeln!(
                    text,
                    "Час джерела: {}",
                    stamp.with_timezone(&tz).format("%d.%m %H:%M:%S")
                );
            }
            if let Some(snapshot_id) = metric.data_api_snapshot_id {
                let _ = write!(text, "Знімок Data API №{snapshot_id}");
                if let Some(observed) = metric.data_api_observed_at_utc {
                    let detection_ms =
                        ((metric.detected_at_utc - observed).num_milliseconds() as f64).max(0.0);
                    let _ = write!(
                        text,
                        " · до виявлення ботом {}",
                        format_delivery_duration(Some(detection_ms))
                    );
                    if let Some(last_delivery_ms) = metric.worst_delivery_milliseconds {
                        let _ = write!(
                            text,
                            " · до останнього підтвердження Telegram {}",
                            format_delivery_duration(Some(detection_ms + last_delivery_ms.max(0.0)))
                        );
                    }
                }
                text.push('\n');
            }
            if !metric.stage_milliseconds.is_empty() {
                let stages: Vec<String> = metric
                    .stage_milliseconds
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{} {}",
                            delivery_stage_label(k),
                            format_delivery_duration(Some(*v))
                        )
                    })
                    .collect();
                let _ = writeln!(text, "Сума часу етапів: {}", stages.join(", "));
            }
            text.push('\n');

            rows.push(vec![InlineButton::callback(
                format!("🔎 Підписки · {}", detected_local.format("%d.%m %H:%M")),
                format!("admin:md:{}|0", compact_manage_selector(&metric.update_id)),
            )]);
        }

        let mut nav = Vec::new();
        if page > 0 {
            nav.push(InlineButton::callback(
                "⬅️",
                format!("admin:metrics:{source_selector}|{}", page - 1),
            ));
        }
        if page + 1 < pages {
            nav.push(InlineButton::callback(
                "➡️",
                format!("admin:metrics:{source_selector}|{}", page + 1),
            ));
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
        rows.push(vec![InlineButton::callback(
            "Постачальники",
            "admin:metrics:sources",
        )]);
        rows.push(vec![InlineButton::callback(
            "🔄 Оновити",
            format!("admin:metrics:{source_selector}|{page}"),
        )]);
    }

    rows.push(vec![InlineButton::callback("⬅️ Адмінка", "admin:users:0")]);

    let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
    let _ =
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows).await?;
    Ok(())
}

/// Renders per-recipient delivery diagnostics for a single update (`admin:md:<update_id>|<page>[|open|all]`).
pub async fn render_schedule_delivery_recipients(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    payload: &str,
    edit_message_id: Option<i32>,
) -> BotResult<()> {
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let parts: Vec<&str> = payload.splitn(3, '|').collect();
    let update_id = parts.first().copied().unwrap_or("").trim();
    let requested_page = parts
        .get(1)
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0) as usize;
    let show_all = parts.get(2).is_some_and(|m| m.trim() == "all");

    let history = ports
        .ops_store
        .load_recent_delivery_metrics(&config.state_db_path(), usize::MAX)
        .await
        .unwrap_or_default();

    let Some(metric) = history
        .iter()
        .find(|m| m.update_id == update_id || compact_manage_selector(&m.update_id) == update_id)
    else {
        return render_schedule_delivery_metrics(
            ports,
            config,
            chat_id,
            user_id,
            "sources",
            edit_message_id,
        )
        .await;
    };

    let mut recipients: Vec<ScheduleDeliveryRecipientSnapshot> = ports
        .ops_store
        .load_delivery_diagnostics(
            &config.state_db_path(),
            &metric.source_key,
            &metric.update_id,
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            show_all || matches!(row.status.as_str(), "pending" | "failed" | "superseded")
        })
        .collect();

    recipients.sort_by(|a, b| {
        let rank = |status: &str| match status {
            "failed" => 0,
            "pending" => 1,
            _ => 2,
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| ordinal_ignore_case_cmp(&a.subscription_id, &b.subscription_id))
    });

    let pages = recipients.len().div_ceil(DIAGNOSTICS_PAGE_SIZE).max(1);
    let page = requested_page.min(pages - 1);
    let mode = if show_all { "all" } else { "open" };
    let tz = config.time_zone();

    let format_clock = |dt: Option<DateTime<Utc>>, zone: Tz| -> String {
        match dt {
            Some(ts) => ts.with_timezone(&zone).format("%d.%m %H:%M:%S").to_string(),
            None => "—".to_string(),
        }
    };

    let (body, rows) = {
        let st = state.borrow();
        let mut text = String::from("🔎 Підписки оновлення графіка\n\n");
        let _ = writeln!(text, "{}", diagnostic_text(Some(&metric.source_name), 100));
        let _ = writeln!(
            text,
            "Виявлено: {}",
            format_clock(Some(metric.detected_at_utc), tz)
        );
        let filter_label = if show_all {
            "Усі підписки"
        } else {
            "Незавершені та пропущені"
        };
        let _ = writeln!(
            text,
            "{filter_label}: {}; сторінка {}/{pages}\n",
            recipients.len(),
            page + 1
        );

        let start = page * DIAGNOSTICS_PAGE_SIZE;
        for recipient in recipients.iter().skip(start).take(DIAGNOSTICS_PAGE_SIZE) {
            let progress = &recipient.progress;
            let _ = write!(
                text,
                "{}",
                diagnostic_text(Some(&recipient.subscription_id), 40)
            );
            if let Some(current) = st.persistent.subscriptions.get(&recipient.subscription_id) {
                if recipient
                    .publication_key
                    .as_deref()
                    .is_some_and(|pk| delivery_publication_key(current) == pk)
                {
                    let _ = write!(
                        text,
                        " · {}",
                        diagnostic_text(Some(&current.address_label), 60)
                    );
                }
            }
            let status_text = match recipient.status.as_str() {
                "delivered" => "сповіщено",
                "unchanged" => "без змін",
                "failed" => "помилка",
                "excluded" => "виключено (блокування)",
                "superseded" => "пропущено",
                _ => "очікує",
            };
            let _ = writeln!(
                text,
                "\nСтан: {status_text}; причина: {}",
                diagnostic_text(Some(delivery_reason_label(&progress.reason_code)), 100)
            );
            let _ = writeln!(
                text,
                "Спроб обробки записано: {}; перша: {}",
                progress.attempts,
                format_clock(progress.first_attempt_at_utc, tz)
            );
            if let Some(first) = progress.first_attempt_at_utc {
                let wait_ms = (first - metric.detected_at_utc).num_milliseconds() as f64;
                let _ = writeln!(
                    text,
                    "До першої спроби: {}",
                    format_delivery_duration(Some(wait_ms))
                );
            }
            let _ = writeln!(
                text,
                "Остання спроба: {}",
                format_clock(progress.last_attempt_at_utc, tz)
            );
            if let Some(retry) = progress.retry_not_before_utc {
                let _ = writeln!(
                    text,
                    "Наступна спроба не раніше: {}",
                    format_clock(Some(retry), tz)
                );
            }
            if let Some(err) = progress
                .last_error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let _ = writeln!(text, "Остання помилка: {}", diagnostic_text(Some(err), 120));
            }
            text.push('\n');
        }

        if recipients.is_empty() {
            text.push_str("Немає підписок для цього фільтра.\n");
        }

        let mut rows: Vec<Vec<InlineButton>> = Vec::new();
        let compact_upd = compact_manage_selector(&metric.update_id);
        let compact_src = compact_manage_selector(&metric.source_key);
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(InlineButton::callback(
                "⬅️",
                format!("admin:md:{compact_upd}|{}|{mode}", page - 1),
            ));
        }
        if page + 1 < pages {
            nav.push(InlineButton::callback(
                "➡️",
                format!("admin:md:{compact_upd}|{}|{mode}", page + 1),
            ));
        }
        if !nav.is_empty() {
            rows.push(nav);
        }

        let toggle_label = if show_all {
            "Незавершені"
        } else {
            "Усі підписки"
        };
        let next_mode = if show_all { "open" } else { "all" };
        rows.push(vec![InlineButton::callback(
            toggle_label,
            format!("admin:md:{compact_upd}|0|{next_mode}"),
        )]);
        rows.push(vec![InlineButton::callback(
            "🔄 Оновити",
            format!("admin:md:{compact_upd}|{page}|{mode}"),
        )]);

        let history_pos = history
            .iter()
            .filter(|m| m.source_key == metric.source_key)
            .take_while(|m| m.update_id != metric.update_id)
            .count();
        let history_page = history_pos / METRICS_PAGE_SIZE;
        rows.push(vec![InlineButton::callback(
            "⬅️ До оновлень",
            format!("admin:metrics:{compact_src}|{history_page}"),
        )]);

        (
            truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN),
            rows,
        )
    };

    let _ =
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows).await?;
    Ok(())
}

/// Computes the uppercase SHA-256 publication key matching `DeliveryMetrics.cs:19-23`.
#[must_use]
pub fn delivery_publication_key(sub: &ChannelSubscriptionState) -> String {
    let target = interactive_sync_target_fingerprint(
        sub.owner_user_id,
        &sub.channel_chat_id,
        sub.message_thread_id,
        &sub.region_id,
        &sub.city,
        &sub.street,
        &sub.house,
        sub.manual_group_key.as_deref(),
        sub.is_all_groups_subscription,
        &sub.selected_line_id,
    );
    let created = dtek_core::time::format_iso8601_o(sub.created_at_utc);
    let mut json = String::with_capacity(160);
    json.push('{');
    push_field_str(&mut json, true, "Target", &target);
    push_field_str(&mut json, false, "CreatedAtUtc", &created);
    json.push('}');
    sha256_upper(json.as_bytes())
}

/// Formats millisecond durations matching `FormatDeliveryDuration` (`"2 хв 5 с"`, `"3.4 с"`, `"120 мс"`, `"—"`).
#[must_use]
pub fn format_delivery_duration(milliseconds: Option<f64>) -> String {
    let Some(raw) = milliseconds else {
        return "—".to_string();
    };
    let ms = if raw.is_finite() { raw.max(0.0) } else { 0.0 };
    let total_secs = ms / 1000.0;
    if total_secs >= 60.0 {
        let mins = (total_secs / 60.0).floor() as i64;
        let secs = (total_secs.floor() as i64) % 60;
        format!("{mins} хв {secs} с")
    } else if total_secs >= 1.0 {
        format!("{total_secs:.1} с")
    } else {
        format!("{ms:.0} мс")
    }
}

/// Maps a delivery metric status code to its Ukrainian UI label.
#[must_use]
pub fn delivery_status_label(status: &str) -> &'static str {
    match status {
        "completed" => "завершено",
        "superseded" => "замінено новішим графіком",
        "partial" => "не всім доставлено",
        _ => "триває",
    }
}

/// Maps a delivery timing stage key to its Ukrainian UI label.
#[must_use]
pub fn delivery_stage_label(stage: &str) -> &str {
    match stage {
        "render" => "PNG/очікування",
        "prefetch" => "підготовка PNG",
        "access" => "доступ API",
        "save" => "БД",
        "send" => "Telegram",
        "fetch" => "дані",
        other => other,
    }
}

/// Maps a delivery diagnostic reason code to its Ukrainian UI label (`DeliveryDiagnostics.cs:48-69`).
#[must_use]
pub fn delivery_reason_label(reason: &str) -> &str {
    match reason {
        "queued" => "чекає черги",
        "unknown" => "причину ще не записано",
        "publishing" => "виконується спроба",
        "delivered" => "сповіщено",
        "unchanged" => "без змін",
        "failed" => "помилка доставки",
        "superseded" => "підключення змінилося",
        "blocked" => "користувач заблокував бота",
        "unknown-send" => "очікування після невизначеної відповіді Telegram",
        "chat-quota" | "same-chat-queue" => "ліміт повідомлень у чаті",
        "telegram-cooldown" => "пауза Telegram",
        "republish-cooldown" | "recently-published" => "пауза після попередньої публікації",
        "publication-lock" => "інша публікація вже виконується",
        "unconfirmed" | "changed-since-confirmation" => "очікує перевірки адреси",
        "regular-turn-newer" | "regular-turn-after-change" => "очікує звичайної перевірки адреси",
        "group-transition" | "line-confirmation" => "потрібне підтвердження групи або лінії",
        "house-not-confirmed" | "house_data_unconfirmed" | "awaiting_house_observation" => {
            "немає підтверджених даних будинку"
        }
        "street_data_unconfirmed" => "постачальник не підтвердив перелік будинків",
        "provider_backoff" => "пауза після збою постачальника",
        "collection_paused" => "збирання даних адреси призупинено",
        "house-unreadable" => "не вдалося прочитати дані будинку",
        "house-inactive" => "відстеження будинку призупинено",
        "no-regional-data" => "очікує графіка регіону",
        "provider_error" => "помилка постачальника",
        "observation_expired" => "дані адреси застаріли",
        "no-group" => "очікує визначення групи",
        "sync-error" => "потрібна повторна перевірка адреси",
        "not-published-yet" => "потрібна перша звичайна публікація",
        "paused" => "підписка на паузі",
        "gone" => "підписку видалено",
        "region" | "route" | "changed-target" => "підключення змінилося",
        "render-error" => "помилка генерації PNG",
        "telegram-error" => "помилка Telegram",
        "rate-limited" => "Telegram обмежив частоту",
        "data-unavailable" => "очікує даних джерела",
        "delivery-exception" => "помилка обробки доставки",
        "pending-publication" => "очікує наступної спроби публікації",
        other => other,
    }
}
