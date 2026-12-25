//! Delivery metrics & per-update recipient diagnostics views for `/admin`.
//!
//! Ported from `TelegramChannelOutageBotHostedService.DeliveryMetrics.cs`
//! and `TelegramChannelOutageBotHostedService.DeliveryDiagnostics.cs`.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use dtek_core::comparers::ordinal_ignore_case_cmp;
use dtek_core::models::{ChannelSubscriptionState, ScheduleDeliveryMetric};

use crate::admin::{
    diagnostic_text, send_or_edit_inline_keyboard, send_private_text_safe,
    truncate_diagnostic_text, TELEGRAM_TEXT_SAFE_MAX_LEN,
};
use crate::error::BotResult;
use crate::fingerprints::{interactive_sync_target_fingerprint, push_field_str, sha256_upper};
use crate::parsing::{compact_manage_selector, sanitize_for_telegram_html};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, QueueHealth};
use crate::state::BotRuntimeState;

const SOURCES_PAGE_SIZE: usize = 8;
const METRICS_PAGE_SIZE: usize = 5;
const DIAGNOSTICS_PAGE_SIZE: usize = 5;

const DELIVERY_EXPLANATION: &str = "Час від виявлення нових годин до прийняття останнього повідомлення Telegram. Фактичне прочитання клієнтом Telegram не повідомляє.";

type Halves = std::collections::BTreeMap<String, String>;

fn hours_match(sub: &ChannelSubscriptionState, day: &str, expected: &Halves) -> bool {
    let Some(message) = sub.day_messages.get(day).filter(|m| m.message_id > 0) else {
        return false;
    };
    let Ok(actual) = serde_json::from_str::<Halves>(&message.published_schedule_halves_json) else {
        return false;
    };
    if sub.is_all_groups_subscription {
        if actual.is_empty() || !message.published_group_key.is_empty() {
            return false;
        }
        let Some(selection) = sub
            .post_appearance_settings
            .as_ref()
            .map(|settings| &settings.selected_group_keys)
            .filter(|keys| !keys.is_empty())
        else {
            return actual == *expected;
        };
        // Match regional_selection: only selected queues published for this day
        // are present in the saved post. Both maps use the same key ordering.
        let selected: std::collections::HashSet<_> = selection.iter().map(String::as_str).collect();
        return actual.iter().eq(expected
            .iter()
            .filter(|(group, _)| selected.contains(group.as_str())));
    }
    let Some(group) = sub.group_key.as_deref().filter(|g| !g.is_empty()) else {
        return false;
    };
    message.published_group_key.eq_ignore_ascii_case(group)
        && expected
            .get(group)
            .is_some_and(|hours| actual.get(group) == Some(hours))
}

fn sync_reason(e: &str) -> &'static str {
    if e.starts_with("Відстеження адреси призупинено") {
        "пауза в API"
    } else if e.starts_with("Адресу ще не підключено") {
        "без прив’язки"
    } else if e.starts_with("obsolete-group:") {
        "група відсутня"
    } else if e.contains("Telegram") {
        "Telegram"
    } else {
        "інші"
    }
}

pub(super) fn sync_breakdown(st: &BotRuntimeState) -> String {
    let mut reasons = std::collections::BTreeMap::new();
    for e in st
        .persistent
        .subscriptions
        .values()
        .filter(|s| s.enabled)
        .filter_map(|s| s.last_sync_error.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        *reasons.entry(sync_reason(e)).or_insert(0) += 1;
    }
    reasons
        .into_iter()
        .map(|(why, n)| format!("{why} {n}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn unconfirmed_group(sub: &ChannelSubscriptionState, data_api: bool) -> bool {
    if !sub.enabled || sub.is_all_groups_subscription {
        return false;
    }
    if sub.line_selection_needs_confirmation
        || crate::outage_text::is_obsolete_group_error(sub.last_sync_error.as_deref())
    {
        return true;
    }
    if sub
        .manual_group_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return false;
    }
    let Some(group) = sub
        .group_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
    else {
        return true;
    };
    let reference = sub.group_label.as_deref().is_some_and(|label| {
        label
            .trim_end()
            .ends_with(dtek_core::display::ScheduleCaptionBuilder::REFERENCE_GROUP_SUFFIX)
    });
    reference
        || (data_api
            && crate::publication::flow::is_data_api_personal_address(sub)
            && sub
                .last_confirmed_group_key
                .as_deref()
                .is_none_or(|saved| !group.eq_ignore_ascii_case(saved)))
}

/// Queue gauges are point-in-time counts. The deadline counter only covers observed
/// reminders during this process and must never be presented as a durable daily total.
pub(super) fn append_delivery_health(
    text: &mut String,
    st: &BotRuntimeState,
    data_api: bool,
    queue: Option<&QueueHealth>,
) {
    let unconfirmed = st
        .persistent
        .subscriptions
        .values()
        .filter(|sub| unconfirmed_group(sub, data_api))
        .count();
    let _ = writeln!(
        text,
        "Активних підписок із непідтвердженою групою зараз — {unconfirmed}."
    );
    if let Some(q) = queue {
        let _ = writeln!(
            text,
            "Відкладених адресних сповіщень зараз — {}. Повторних спроб для змін у поточній черзі — {}.",
            q.deferred_house, q.retry_attempts
        );
    } else {
        text.push_str("Дані про відкладені сповіщення та повторні спроби недоступні.\n");
    }
    let missed = crate::publication::health::missed_reminders()
        .filter(|_| data_api)
        .map_or_else(|| "дані недоступні".to_owned(), |n| n.to_string());
    let _ = writeln!(
        text,
        "Прострочених нагадувань від запуску бота (допуск {} с) — {missed}.",
        dtek_core::schedule::ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS
    );
}

// Compare the persisted message baseline with a recent valid probe. A later
// regular sync can close the gap without rewriting the original batch history.
fn current_hours(st: &BotRuntimeState, source: &str, tz: Tz, now: DateTime<Utc>) -> String {
    use crate::publication::flow::{delivery_source_key, resolve_target_day_epochs};
    use dtek_core::schedule::ScheduleChangeBaseline;
    let subs: Vec<_> = st
        .persistent
        .subscriptions
        .values()
        .filter(|s| s.enabled && delivery_source_key(&s.region_id) == source)
        .collect();
    let Some(first) = subs.first() else {
        return "немає активних підписок".into();
    };
    let paused = subs
        .iter()
        .filter(|s| {
            s.last_sync_error
                .as_deref()
                .is_some_and(|e| sync_reason(e) == "пауза в API")
        })
        .count();
    let errors = subs
        .iter()
        .filter(|s| {
            s.last_sync_error
                .as_deref()
                .is_some_and(|e| !e.trim().is_empty())
        })
        .count()
        - paused;
    let mut parts = Vec::new();
    if let Some(root) = crate::publication::health::current_schedule(&first.region_id, now) {
        for epoch in resolve_target_day_epochs(&root, tz, now) {
            let Some(date) = DateTime::from_timestamp(epoch, 0) else {
                continue;
            };
            let all = ScheduleChangeBaseline::read_day_halves(&root, epoch, None);
            if all.is_empty() {
                continue;
            }
            let Ok(expected) =
                serde_json::from_str::<Halves>(&ScheduleChangeBaseline::encode(&all))
            else {
                continue;
            };
            let key = epoch.to_string();
            let count = subs
                .iter()
                .filter(|s| hours_match(s, &key, &expected))
                .count();
            parts.push(format!(
                "{} {count}/{}",
                date.with_timezone(&tz).format("%d.%m"),
                subs.len()
            ));
        }
    }
    if parts.is_empty() {
        parts.push("очікуємо графік".to_owned());
    }
    if paused > 0 {
        parts.push(format!("пауза {paused}"));
    }
    if errors > 0 {
        parts.push(format!("помилки {errors}"));
    }
    parts.join(" · ")
}

/// Appends the compact per-source delivery summary onto the `/admin` users panel.
pub fn append_schedule_delivery_metrics_summary(
    text: &mut String,
    history: &[ScheduleDeliveryMetric],
    st: &BotRuntimeState,
    tz: Tz,
) {
    text.push_str("\nЗбіг годин у збережених дописах за датою · час останньої розсилки\n");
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
            "• {} — {} · {}",
            sanitize_for_telegram_html(&metric.source_name),
            current_hours(st, &metric.source_key, tz, Utc::now()),
            format_delivery_duration(metric.worst_delivery_milliseconds)
        );
    }
}

/// Renders either the source overview (`admin:metrics:sources`) or per-source history
/// (`admin:metrics:<source_key>|<page>`).
pub async fn render_schedule_delivery_metrics(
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

    let db = config.state_db_path();
    let mut text = String::from("📊 Доставка оновлень графіків\n\n");
    let mut rows: Vec<Vec<InlineButton>> = Vec::new();

    let mut parts = payload.splitn(2, '|');
    let first = parts.next().unwrap_or("sources").trim();
    let second = parts.next().unwrap_or("0").trim();

    if first.is_empty() || first.eq_ignore_ascii_case("sources") {
        let _ = writeln!(text, "{DELIVERY_EXPLANATION}\n");
        let now = Utc::now();
        let queue = ports
            .ops_store
            .queue_health(&config.state_db_path(), now)
            .await
            .ok()
            .flatten();
        append_delivery_health(
            &mut text,
            &state.borrow(),
            crate::fsm::helpers::data_api_enabled(ports, config),
            queue.as_ref(),
        );
        text.push_str(&crate::publication::health::summary(now, queue.as_ref()));
        text.push_str(&crate::publication::health::probe_summary(now, config));
        let mut sources = ports.ops_store.load_delivery_overview(&db).await?;
        sources.sort_by(|a, b| ordinal_ignore_case_cmp(&a.source_name, &b.source_name));
        let pages = sources.len().div_ceil(SOURCES_PAGE_SIZE).max(1);
        let page = second.parse::<usize>().unwrap_or(0).min(pages - 1);
        if pages > 1 {
            let _ = writeln!(text, "Постачальники · сторінка {}/{pages}", page + 1);
        }
        if sources.is_empty() {
            text.push_str(
                "Історія з’явиться після виявлення зміни графіка. Перший отриманий графік задає початковий стан.\n",
            );
        }

        for latest in sources
            .iter()
            .skip(page * SOURCES_PAGE_SIZE)
            .take(SOURCES_PAGE_SIZE)
        {
            let source_key = &latest.source_key;
            let _ = writeln!(
                text,
                "• {}: останнє {} — {}",
                sanitize_for_telegram_html(&latest.source_name),
                format_delivery_duration(latest.worst_delivery_milliseconds),
                delivery_status_label(&latest.status)
            );
            let _ = writeln!(
                text,
                "  Підписок {} · Telegram прийняв {} · помилки {}",
                latest.expected, latest.delivered, latest.failed
            );
            let _ = writeln!(
                text,
                "  Без змін {} · пропущено {} · виключено {}",
                latest.unchanged, latest.superseded, latest.excluded
            );
            let _ = writeln!(
                text,
                "  Збіг годин у дописах — {}",
                current_hours(&state.borrow(), source_key, config.time_zone(), Utc::now())
            );
            if latest.remaining() > 0 {
                let _ = writeln!(
                    text,
                    "  Ще не підтверджено отримувачів — {}",
                    latest.remaining()
                );
            }
            rows.push(vec![InlineButton::callback(
                latest.source_name.clone(),
                format!("admin:metrics:{}|0", compact_manage_selector(source_key)),
            )]);
        }
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(InlineButton::callback(
                "⬅️",
                format!("admin:metrics:sources|{}", page - 1),
            ));
        }
        nav.push(InlineButton::callback(
            "🔄 Оновити",
            format!("admin:metrics:sources|{page}"),
        ));
        if page + 1 < pages {
            nav.push(InlineButton::callback(
                "➡️",
                format!("admin:metrics:sources|{}", page + 1),
            ));
        }
        rows.push(nav);
    } else {
        let source = if first.starts_with('~') {
            ports
                .ops_store
                .load_delivery_overview(&db)
                .await?
                .into_iter()
                .find(|m| compact_manage_selector(&m.source_key) == first)
                .map(|m| m.source_key)
                .unwrap_or_else(|| first.to_owned())
        } else {
            first.to_owned()
        };
        let requested_page = second.parse::<usize>().unwrap_or_default();
        let result = ports
            .ops_store
            .load_delivery_history(&db, &source, requested_page, METRICS_PAGE_SIZE)
            .await?;
        let pages = result.total.div_ceil(METRICS_PAGE_SIZE).max(1);
        let page = requested_page.min(pages - 1);
        let metrics = result.rows;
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
            "Показано до 100 останніх оновлень постачальника. Сторінка {}/{pages}\n",
            page + 1
        );
        text.push_str("Блокування бота виключає адресу з поточного підрахунку.\n\n");

        let tz = config.time_zone();
        for metric in &metrics {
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
            if let Some(finished) = metric.finished_at_utc {
                let elapsed = (finished - metric.detected_at_utc)
                    .num_milliseconds()
                    .max(0);
                let _ = writeln!(
                    text,
                    "Розсилку завершено {} · тривалість {}",
                    finished.with_timezone(&tz).format("%d.%m %H:%M:%S"),
                    format_delivery_duration(Some(elapsed as f64))
                );
            }
            if let Some(queue_wait) = metric.worst_queue_wait_milliseconds {
                let _ = writeln!(
                    text,
                    "До першої спроби (найгірше): {}",
                    format_delivery_duration(Some(queue_wait))
                );
            }
            let _ = writeln!(
                text,
                "Підписок {} · Telegram прийняв {} · помилки {}",
                metric.expected, metric.delivered, metric.failed
            );
            let waiting_without_error = (metric.remaining() - metric.failed).max(0);
            let _ = writeln!(
                text,
                "Без змін {} · у черзі {waiting_without_error} · пропущено {} · заблоковано {}",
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
                            format_delivery_duration(Some(
                                detection_ms + last_delivery_ms.max(0.0)
                            ))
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
                format!("admin:md:{}|0", update_selector(&metric.update_id)),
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

// UUIDs fit directly even with page/filter suffixes. Old, longer identifiers
// keep the compact callback representation for compatibility.
fn update_selector(id: &str) -> String {
    if id.len() <= 36 && !id.contains('|') {
        id.to_owned()
    } else {
        compact_manage_selector(id)
    }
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

    let db = config.state_db_path();
    let selected = if update_id.starts_with('~') {
        // Only old callbacks need hash resolution. Normal UUID callbacks use an indexed lookup.
        let legacy = ports
            .ops_store
            .load_recent_delivery_metrics(&db, usize::MAX)
            .await?;
        if let Some(row) = legacy
            .iter()
            .find(|m| compact_manage_selector(&m.update_id) == update_id)
        {
            ports
                .ops_store
                .load_delivery_update(&db, &row.update_id)
                .await?
        } else {
            None
        }
    } else {
        ports.ops_store.load_delivery_update(&db, update_id).await?
    };
    let Some((metric, history_pos)) = selected else {
        return render_schedule_delivery_metrics(
            state,
            ports,
            config,
            chat_id,
            user_id,
            "sources",
            edit_message_id,
        )
        .await;
    };

    let result = ports
        .ops_store
        .load_delivery_page(
            &db,
            &metric,
            show_all,
            requested_page,
            DIAGNOSTICS_PAGE_SIZE,
        )
        .await?;
    let percentiles = result.percentiles;
    let missing_rows = result.saved == 0 && metric.expected + metric.excluded > 0;
    let recipients = result.rows;
    let pages = result.total.div_ceil(DIAGNOSTICS_PAGE_SIZE).max(1);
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
        if let Some((count, p50, p95)) = percentiles {
            let _ = writeln!(
                text,
                "Telegram підтвердив {count} підписок · p50 {} · p95 {}",
                format_delivery_duration(Some(p50)),
                format_delivery_duration(Some(p95))
            );
        }
        let filter_label = if show_all {
            "Усі підписки"
        } else {
            "Незавершені та пропущені"
        };
        let _ = writeln!(
            text,
            "{filter_label}: {}; сторінка {}/{pages}\n",
            result.total,
            page + 1
        );

        for recipient in &recipients {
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
            if let Some(accepted) = recipient.accepted_at_utc {
                let _ = writeln!(
                    text,
                    "Telegram підтвердив о {}",
                    format_clock(Some(accepted), tz)
                );
            }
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

        if missing_rows {
            text.push_str("Для цього оновлення збережено лише загальні показники.\n");
        } else if recipients.is_empty() {
            text.push_str("Немає підписок для цього фільтра.\n");
        }

        let mut rows: Vec<Vec<InlineButton>> = Vec::new();
        let compact_upd = update_selector(&metric.update_id);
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
        "partial" => "частину пропущено",
        _ => "триває",
    }
}

/// Maps a delivery timing stage key to its Ukrainian UI label.
#[must_use]
pub fn delivery_stage_label(stage: &str) -> &str {
    match stage {
        "render" => "PNG/очікування",
        "prefetch" => "підготовка PNG",
        "access" => "перевірка адреси",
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
        "unknown-send" => "Telegram не підтвердив результат надсилання",
        "post-send-error" => "помилка після підтвердження Telegram",
        "newer-update" => "вже є новіший графік",
        "stale-schedule" => "графік більше не актуальний",
        "watch-reset" => "перезапущено відстеження графіків",
        "chat-quota" | "same-chat-queue" => "ліміт повідомлень у чаті",
        "telegram-cooldown" => "пауза Telegram",
        "republish-cooldown" | "recently-published" => "пауза після попередньої публікації",
        "publication-lock" => "інша публікація вже виконується",
        "unconfirmed" | "changed-since-confirmation" => "очікує перевірки адреси",
        "regular-turn-newer" | "regular-turn-after-change" => {
            "звичайна перевірка вже отримала новіші дані"
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_health_counts_active_uncertain_subscriptions_once() {
        let mut sub = ChannelSubscriptionState {
            enabled: true,
            region_id: "kyiv".into(),
            street: "Тестова".into(),
            house: "1".into(),
            group_key: Some("GPV1.1".into()),
            ..Default::default()
        };
        assert!(!unconfirmed_group(&sub, false));
        assert!(unconfirmed_group(&sub, true));
        sub.last_confirmed_group_key = Some("GPV2.1".into());
        assert!(unconfirmed_group(&sub, true));
        sub.last_confirmed_group_key = sub.group_key.clone();
        assert!(!unconfirmed_group(&sub, true));
        sub.group_label = Some("Група 1.1 (довідковий графік)".into());
        assert!(unconfirmed_group(&sub, true));
        sub.manual_group_key = sub.group_key.clone();
        assert!(!unconfirmed_group(&sub, true));
        sub.last_sync_error = Some("obsolete-group: 1.1".into());
        assert!(unconfirmed_group(&sub, true));
        sub.last_sync_error = None;
        sub.line_selection_needs_confirmation = true;
        assert!(unconfirmed_group(&sub, true));
        sub.enabled = false;
        assert!(!unconfirmed_group(&sub, true));
        sub.enabled = true;
        sub.is_all_groups_subscription = true;
        assert!(!unconfirmed_group(&sub, true));
    }

    #[test]
    fn delivery_health_distinguishes_missing_queue_from_zero_without_exposing_addresses() {
        let (mut st, _) = BotRuntimeState::new();
        st.persistent.subscriptions.insert(
            "private-id".into(),
            ChannelSubscriptionState {
                enabled: true,
                address_label: "private-address".into(),
                ..Default::default()
            },
        );
        let mut text = String::new();
        append_delivery_health(&mut text, &st, false, None);
        assert!(text.contains("непідтвердженою групою зараз — 1"));
        assert!(text.contains("повторні спроби недоступні"));
        assert!(text.contains("допуск 90 с) — дані недоступні"));
        assert!(!text.contains("private"));
        text.clear();
        let queue = QueueHealth {
            retry_attempts: 7,
            ..Default::default()
        };
        append_delivery_health(&mut text, &st, true, Some(&queue));
        assert!(text.contains("адресних сповіщень зараз — 0"));
        assert!(text.contains("змін у поточній черзі — 7"));
        assert!(text.contains("від запуску бота (допуск 90 с)"));
    }

    #[test]
    fn regional_coverage_matches_the_selected_queues_available_on_that_day() {
        use dtek_core::models::{DayMessageState, PostAppearanceSettings};
        let mut expected = Halves::from([
            ("GPV1.1".into(), "0".repeat(48)),
            ("GPV2.1".into(), "1".repeat(48)),
        ]);
        let matches = |selection: &[&str], actual: &Halves, expected: &Halves| {
            let mut sub = ChannelSubscriptionState {
                is_all_groups_subscription: true,
                post_appearance_settings: Some(PostAppearanceSettings {
                    selected_group_keys: selection.iter().map(|key| key.to_string()).collect(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            sub.day_messages.insert(
                "day".into(),
                DayMessageState {
                    message_id: 1,
                    published_schedule_halves_json: serde_json::to_string(actual).unwrap(),
                    ..Default::default()
                },
            );
            hours_match(&sub, "day", expected)
        };
        let post = Halves::from([("GPV2.1".into(), "1".repeat(48))]);
        assert!(matches(&[], &expected, &expected));
        assert!(!matches(&[], &post, &expected));
        assert!(matches(&["GPV2.1"], &post, &expected));
        assert!(!matches(&["GPV2.1"], &expected, &expected));
        assert!(!matches(&["GPV3.1"], &Halves::new(), &expected));

        let selected = ["GPV2.1", "GPV3.1"];
        expected.insert("GPV1.1".into(), "2".repeat(48));
        assert!(matches(&selected, &post, &expected));
        expected.insert("GPV3.1".into(), "0".repeat(48));
        assert!(!matches(&selected, &post, &expected));
        expected.insert("GPV2.1".into(), "0".repeat(48));
        assert!(!matches(&["GPV2.1"], &post, &expected));
    }

    #[test]
    fn later_sync_changes_current_coverage_without_changing_history() {
        use dtek_core::models::DayMessageState;
        let now = DateTime::from_timestamp(1_797_720_000, 0).unwrap();
        let (mut state, _) = BotRuntimeState::new();
        let mut sub = ChannelSubscriptionState {
            enabled: true,
            region_id: "test_coverage".into(),
            group_key: Some("GPV5.1".into()),
            ..Default::default()
        };
        let day = "1797717600";
        let key = "TEST_COVERAGE|api";
        let slots: serde_json::Map<_, _> = (1..=24)
            .map(|i| (i.to_string(), serde_json::json!("yes")))
            .collect();
        crate::publication::health::remember_schedule(
            key,
            serde_json::json!({"fact":{"data":{(day):{"GPV5.1":slots}}}}),
        );
        crate::publication::health::probe_result(key, now, chrono::Duration::seconds(60), true);
        let coverage = |state: &BotRuntimeState| {
            current_hours(state, "test_coverage", chrono_tz::Europe::Kyiv, now)
        };
        state
            .persistent
            .subscriptions
            .insert("one".into(), sub.clone());
        assert!(coverage(&state).contains("0/1"));
        sub.day_messages.insert(
            day.into(),
            DayMessageState {
                message_id: 123,
                published_group_key: "GPV5.1".into(),
                published_schedule_halves_json: serde_json::json!({"GPV5.1":"0".repeat(48)})
                    .to_string(),
                ..Default::default()
            },
        );
        state
            .persistent
            .subscriptions
            .insert("one".into(), sub.clone());
        assert!(coverage(&state).contains("1/1"));
        sub.group_key = Some("GPV1.1".into());
        sub.last_sync_error = Some("Відстеження адреси призупинено.".into());
        state
            .persistent
            .subscriptions
            .insert("one".into(), sub.clone());
        assert!(coverage(&state).contains("0/1 · пауза 1"));
        crate::publication::health::probe_result(key, now, chrono::Duration::seconds(60), false);
        assert!(coverage(&state).contains("очікуємо графік"));
        crate::publication::health::forget_probe(key);
        sub.enabled = false;
        state.persistent.subscriptions.insert("one".into(), sub);
        assert!(coverage(&state).contains("немає активних"));
    }

    #[test]
    fn delivery_percentiles_only_include_confirmed_subscriptions() {
        use dtek_core::models::{DeliveryRecipientsPage, ScheduleDeliveryRecipientSnapshot};
        let acceptance_percentiles = |rows: &[ScheduleDeliveryRecipientSnapshot], start| {
            DeliveryRecipientsPage::paged(rows.to_vec(), start, false, 0, DIAGNOSTICS_PAGE_SIZE)
                .percentiles
        };
        let start = DateTime::<Utc>::UNIX_EPOCH;
        let mut rows: Vec<_> = (1..=20)
            .map(|n| ScheduleDeliveryRecipientSnapshot {
                subscription_id: n.to_string(),
                status: "delivered".into(),
                accepted_at_utc: Some(start + chrono::Duration::seconds(n)),
                first_accepted_at_utc: None,
                progress: Default::default(),
                publication_key: None,
            })
            .collect();
        let mut failed = rows[19].clone();
        failed.status = "failed".into();
        rows.push(failed);
        assert_eq!(
            acceptance_percentiles(&rows, start),
            Some((20, 10_000.0, 19_000.0))
        );
        assert_eq!(acceptance_percentiles(&[], start), None);
    }
}
