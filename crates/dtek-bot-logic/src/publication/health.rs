//! Aggregate worker counters for the administrator. No user or chat identifiers.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};

use super::PublishContext;
use crate::ports::QueueHealth;
use dtek_core::models::ChannelSubscriptionState;
use dtek_storage::setup_attempts::Progress;

static LAST_POLL: AtomicI64 = AtomicI64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);
static INCOMPLETE: AtomicU64 = AtomicU64::new(0);
static MISSED: AtomicU64 = AtomicU64::new(0);
static REMINDERS_STARTED: AtomicBool = AtomicBool::new(false);
static RENDER_FAILURES: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct ProbeHealth {
    interval: chrono::Duration,
    last_success: Option<DateTime<Utc>>,
    failed: bool,
    schedule: Option<std::sync::Arc<serde_json::Value>>,
}

impl ProbeHealth {
    fn delayed(&self, now: DateTime<Utc>) -> bool {
        self.failed
            || self
                .last_success
                .is_none_or(|at| now - at > self.interval * 2)
    }
}

// The operator may keep publishing the same valid schedule for days. Track
// successful checks independently from changes and from Telegram send times.
static PROBES: LazyLock<parking_lot::Mutex<BTreeMap<String, ProbeHealth>>> =
    LazyLock::new(Default::default);

pub(crate) fn remember_schedule(key: &str, root: serde_json::Value) {
    PROBES.lock().entry(key.to_owned()).or_default().schedule = Some(std::sync::Arc::new(root));
}

pub(crate) fn current_schedule(
    region: &str,
    now: DateTime<Utc>,
) -> Option<std::sync::Arc<serde_json::Value>> {
    let probes = PROBES.lock();
    let region = region.to_ascii_uppercase();
    let probe = probes
        .get(&format!("{region}|api"))
        .or_else(|| probes.get(&format!("{region}|site")))?;
    if probe.delayed(now) {
        return None;
    }
    probe.schedule.clone()
}

pub(crate) fn probe_result(key: &str, now: DateTime<Utc>, interval: chrono::Duration, valid: bool) {
    let mut probes = PROBES.lock();
    let probe = probes.entry(key.to_owned()).or_default();
    probe.interval = interval;
    probe.failed = !valid;
    if valid {
        probe.last_success = Some(now);
    }
}

pub(crate) fn forget_probe(key: &str) {
    PROBES.lock().remove(key);
}

pub(crate) fn probe_summary(now: DateTime<Utc>, config: &crate::ports::BotRuntimeConfig) -> String {
    let probes = PROBES.lock();
    if probes.is_empty() {
        return String::new();
    }
    let mut text = String::new();
    let delayed = probes.values().filter(|p| p.delayed(now)).count();
    let _ = writeln!(
        text,
        "Регіональних перевірок із затримкою або помилкою — {delayed} з {}.",
        probes.len()
    );
    for (key, probe) in probes.iter().filter(|(_, p)| p.delayed(now)).take(5) {
        let (region, route) = key.split_once('|').unwrap_or((key, ""));
        let name = crate::parsing::sanitize_for_telegram_html(&config.region_display_name(region));
        let via = if route == "api" { "API" } else { "сайт" };
        let age = probe.last_success.map_or_else(
            || "ще немає".to_string(),
            |at| format!("{} с тому", (now - at).num_seconds().max(0)),
        );
        let _ = writeln!(
            text,
            "• {name} ({via}) · остання успішна перевірка {age} · інтервал {} с",
            probe.interval.num_seconds()
        );
    }
    text.push('\n');
    text
}

pub(crate) fn render_failed() {
    RENDER_FAILURES.fetch_add(1, Relaxed);
}

pub(crate) fn reminder_missed() {
    MISSED.fetch_add(1, Relaxed);
}

pub(crate) fn reminder_tick_started() {
    REMINDERS_STARTED.store(true, Relaxed);
}

pub(crate) fn missed_reminders() -> Option<u64> {
    REMINDERS_STARTED
        .load(Relaxed)
        .then(|| MISSED.load(Relaxed))
}

pub(crate) fn record_poll(now: DateTime<Utc>) {
    LAST_POLL.store(now.timestamp(), Relaxed);
}

pub(crate) fn record_text_fallback() {
    FALLBACKS.fetch_add(1, Relaxed);
}

pub(crate) async fn record_progress(
    ctx: &PublishContext<'_>,
    sub: &ChannelSubscriptionState,
    stage: Progress,
    at: DateTime<Utc>,
) {
    let Some(attempt) = &sub.setup_attempt else {
        return;
    };
    let bit = match stage {
        Progress::Waiting => 1,
        Progress::Ready => 2,
        Progress::Accepted => 4,
        Progress::Check => return,
    };
    let recorded = attempt.recorded.load(Relaxed);
    if recorded & bit != 0 || (bit == 1 && recorded & 2 != 0) {
        return;
    }
    if ctx
        .ports
        .ops_store
        .record_setup_progress(&ctx.config.state_db_path(), &attempt.id, stage, at)
        .await
        .is_ok()
    {
        attempt.recorded.fetch_or(bit, Relaxed);
    } else {
        tracing::warn!(?stage, "Could not persist setup timing");
    }
}

pub(crate) async fn observe_schedule(
    ctx: &PublishContext<'_>,
    sub: &ChannelSubscriptionState,
    day_epoch: i64,
    valid: bool,
    has_data: bool,
) {
    if !valid && has_data {
        INCOMPLETE.fetch_add(1, Relaxed);
    }
    // An unpublished tomorrow must not count as waiting for today's schedule.
    let tz = ctx.config.time_zone();
    if valid
        || DateTime::<Utc>::from_timestamp(day_epoch, 0).is_some_and(|d| {
            d.with_timezone(&tz).date_naive() == ctx.now_utc.with_timezone(&tz).date_naive()
        })
    {
        record_progress(
            ctx,
            sub,
            if valid {
                Progress::Ready
            } else {
                Progress::Waiting
            },
            Utc::now(),
        )
        .await;
    }
}

fn seconds(n: Option<i64>) -> String {
    n.map_or_else(|| "—".into(), |n| format!("{n} с"))
}

pub(crate) fn summary(now: DateTime<Utc>, queue: Option<&QueueHealth>) -> String {
    let mut text = String::new();
    if let Some(q) = queue {
        let _ = writeln!(
            text,
            "У черзі змін — {}, найбільше спроб для однієї зміни — {}.",
            q.pending, q.max_attempts
        );
        if q.oldest_ready_secs > 0 {
            let _ = writeln!(
                text,
                "Найдовше очікування після призначеного часу — {} с.",
                q.oldest_ready_secs
            );
        }
        let _ = writeln!(
            text,
            "Адресних сповіщень до повтору — {}. Призупинено через втрату доступу — {}.",
            q.overdue_house, q.lost_access
        );
    } else {
        text.push_str("Дані черги недоступні.\n");
    }
    let last = LAST_POLL.load(Relaxed);
    if last > 0 {
        let _ = writeln!(
            text,
            "Останнє успішне опитування Telegram — {} с тому.",
            (now.timestamp() - last).max(0)
        );
    } else {
        text.push_str("Після запуску ще немає успішного опитування Telegram.\n");
    }
    let _ = writeln!(text, "Від запуску бота — неповних або довідкових перевірок {}, збоїв зображення {}, переходів на текст {}.",
        INCOMPLETE.load(Relaxed), RENDER_FAILURES.load(Relaxed), FALLBACKS.load(Relaxed));
    if let Some(setup) = queue.and_then(|q| q.setup.as_ref()) {
        let _ = writeln!(text, "За 7 днів — розпочато {}, нових підключень {}, змінено {}, закрито без збереження {}, ручних перевірок {}.",
            setup.started, setup.created, setup.edited, setup.closed, setup.checks);
        let _ = writeln!(text, "Очікують графіка {}, отримали придатний графік {}, Telegram підтвердив {}. Середній час від старту до збереження / графіка / підтвердження — {} / {} / {}.",
            setup.waiting, setup.ready, setup.accepted, seconds(setup.save_secs), seconds(setup.ready_secs), seconds(setup.accepted_secs));
    }
    text.push('\n');
    text
}

/// One warning per incident and a recovery once no alert condition remains.
pub(crate) async fn check_backlog(
    ctx: &PublishContext<'_>,
    scope: &str,
) -> crate::error::BotResult<()> {
    use crate::ports::SendTextRequest;
    use dtek_storage::queue_alerts::Notice;
    let path = ctx.config.state_db_path();
    let store = &ctx.ports.ops_store;
    for &admin in &ctx.config.bot.admin_user_ids {
        if admin <= 0 {
            continue;
        }
        let chat = admin.to_string();
        let recipient = crate::fingerprints::sha256_upper(format!("{scope}|{admin}").as_bytes());
        let Some(notice) = store
            .queue_notice(&path, scope, &recipient, ctx.now_utc, None)
            .await?
        else {
            continue;
        };
        let text = match notice {
            Notice::Stalled => "⚠️ Щонайменше 3 хвилини немає прогресу для одного з оновлень. Перевірте чергу в /admin.".to_string(),
            Notice::Overdue => "⚠️ Одне з оновлень обробляється вже 10 хвилин або довше. Подробиці в /admin.".into(),
            Notice::Critical => "⚠️ Критична помилка доступу до API або збереження оновлень. Перевірте роботу бота та /admin.".into(),
            Notice::Cleared => "✅ Критичних помилок і тривалих затримок у черзі вже немає. Стан графіків можна перевірити в /admin.".into(),
        };
        let result = ctx
            .ports
            .telegram
            .send_text(
                &ctx.config.bot.bot_token,
                SendTextRequest {
                    chat_id: chat.clone(),
                    text,
                    lane: ctx.lane,
                    remove_reply_keyboard: false,
                    message_thread_id: None,
                    reply_to_message_id: None,
                    disable_notification: ctx.state.is_quiet_chat(&chat, ctx.now_utc),
                },
            )
            .await?;
        if result.is_explicit_rejection && !result.success && super::flow::is_rate_limited(&result)
        {
            let delay = super::flow::read_retry_after(&result)
                .unwrap_or_else(|| chrono::Duration::minutes(1));
            store
                .queue_notice(&path, scope, &recipient, ctx.now_utc + delay, Some(notice))
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_delay_uses_the_source_interval_and_remembers_failures() {
        let now = Utc::now();
        let mut p = ProbeHealth {
            interval: chrono::Duration::seconds(15),
            last_success: Some(now - chrono::Duration::seconds(31)),
            failed: false,
            schedule: None,
        };
        assert!(p.delayed(now));
        p.interval = chrono::Duration::seconds(125);
        assert!(!p.delayed(now));
        p.failed = true;
        assert!(p.delayed(now));
    }

    #[test]
    fn absent_queue_is_not_reported_as_an_empty_queue() {
        let now = Utc::now();
        let unavailable = summary(now, None);
        assert!(unavailable.contains("черги недоступні"));
        assert!(!unavailable.contains("У черзі змін"));
        let queue = QueueHealth {
            setup: None,
            pending: 13,
            max_attempts: 21,
            oldest_ready_secs: 115,
            lost_access: 3,
            overdue_house: 2,
            ..Default::default()
        };
        let report = summary(now, Some(&queue));
        for expected in [
            "змін — 13",
            "зміни — 21",
            "115 с",
            "повтору — 2",
            "доступу — 3",
        ] {
            assert!(report.contains(expected));
        }
    }
}
