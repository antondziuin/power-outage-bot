//! Public status is built exclusively from allowlisted regional metadata.
//! Address observations stay in memory and never enter the public model.
use chrono::{DateTime, Utc};
use dtek_core::{
    models::{
        ChannelSubscriptionState, DtekAddressLookupDisposition as Disposition,
        DtekAddressLookupResult,
    },
    regions::{source_id_for_region, try_get_oe_region},
    time::KYIV_TZ,
};
use dtek_storage::sqlite::{open_rw_create, run_blocking};
use std::{collections::HashMap, fmt::Write, time::Duration};

use crate::{
    error::{BotLogicError as Error, BotResult},
    outage_text::is_source_sync_error,
    ports::{BotPorts, BotRuntimeConfig, EditPhotoMediaRequest, SendLane, SendPhotoRequest},
    publication::is_message_not_modified,
    state::{StateCommand, StateHandle},
};
use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Address {
    Available,
    Waiting,
    Emergency,
}

#[derive(Default, Debug)]
pub(crate) struct Observations {
    addresses: Mutex<HashMap<String, (DateTime<Utc>, Address)>>,
    last: Mutex<HashMap<String, DateTime<Utc>>>,
}

impl Observations {
    pub(crate) fn observe(
        &self,
        sub: &ChannelSubscriptionState,
        lookup: Option<&DtekAddressLookupResult>,
        now: DateTime<Utc>,
    ) {
        let status = match lookup {
            Some(l) if l.disposition == Disposition::EmergencyWithoutSchedule => Address::Emergency,
            Some(l) if l.success && l.disposition == Disposition::Normal => Address::Available,
            _ => Address::Waiting,
        };
        let mut map = self.addresses.lock();
        if map
            .get(&sub.subscription_id)
            .is_none_or(|(time, _)| *time <= now)
        {
            map.insert(sub.subscription_id.clone(), (now, status));
        }
    }
}

// A fresh group schedule resolves the regional incident even when individual
// houses have no applicable hourly schedule. Keep owner and Telegram errors intact.
pub(crate) fn recover_region(state: &StateHandle, id: &str, at: DateTime<Utc>) {
    let snap = state.snapshot();
    let incident = snap.source_sync_regions.get(id);
    if !incident.is_some_and(|r| {
        r.is_unavailable || !r.failing_subscription_ids.is_empty() || !r.pending_alerts.is_empty()
    }) && !snap.subscriptions.values().any(|s| {
        s.region_id == id && s.enabled && is_source_sync_error(s.last_sync_error.as_deref())
    }) {
        return;
    }
    let region = id.to_owned();
    let _ = state.post(StateCommand::MutateSourceSyncRegion {
        mutate: Box::new(move |p| {
            let mut changed = false;
            if let Some(r) = p.source_sync_regions.get_mut(&region) {
                if r.unavailable_since_utc.is_some_and(|since| since > at) {
                    return false;
                }
                r.is_unavailable = false;
                r.unavailable_since_utc = None;
                r.last_error = None;
                r.failing_subscription_ids.clear();
                r.affected_subscription_ids.clear();
                r.pending_alerts.clear();
                changed = true;
            }
            for s in p
                .subscriptions
                .values_mut()
                .filter(|s| s.enabled && s.region_id == region)
            {
                if is_source_sync_error(s.last_sync_error.as_deref()) {
                    s.last_sync_error = s
                        .last_owner_notified_sync_error
                        .clone()
                        .filter(|e| !is_source_sync_error(Some(e)));
                    changed = true;
                }
            }
            changed
        }),
    });
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Health {
    Ready,
    Delayed,
    Empty,
    Unknown,
}

#[derive(Debug)]
struct Row {
    name: &'static str,
    health: Health,
    received: Option<DateTime<Utc>>,
}

fn name(id: &str) -> Option<&'static str> {
    Some(match id {
        "kyiv" | "k" => "Київ",
        "kyiv_obl" => "Київська",
        "dnipro" => "Дніпропетровська",
        "donetsk" => "Донецька",
        "odesa" => "Одеська",
        "mykolaiv_obl" => "Миколаївська",
        _ => try_get_oe_region(Some(id))?
            .display_name
            .split(" обл.")
            .next()?,
    })
}

pub(crate) fn has_groups(fact: &Value, now: DateTime<Utc>) -> bool {
    let today = now.with_timezone(&KYIV_TZ).date_naive();
    fact.get("data")
        .and_then(Value::as_object)
        .is_some_and(|days| {
            days.iter().any(|(key, groups)| {
                let Some(day) = key
                    .parse::<i64>()
                    .ok()
                    .and_then(|n| DateTime::from_timestamp(n, 0))
                else {
                    return false;
                };
                let date = day.with_timezone(&KYIV_TZ).date_naive();
                (date == today || Some(date) == today.succ_opt())
                    && groups.as_object().is_some_and(|g| {
                        g.iter().any(|(k, v)| {
                            k.starts_with("GPV")
                                && v.as_object().is_some_and(|slots| !slots.is_empty())
                        })
                    })
            })
        })
}

async fn read_region(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    id: &str,
    now: DateTime<Utc>,
) -> Option<(Health, Option<DateTime<Utc>>)> {
    if let Some(source) = source_id_for_region(id) {
        let r = ports.data_api.as_ref()?.get_region(source).await.ok()?;
        if r.source_id != source || !r.fact.is_object() || !r.preset.is_object() {
            return None;
        }
        if !has_groups(&r.fact, now) {
            return Some((Health::Empty, None));
        }
        let checked = r
            .last_checked_at
            .as_deref()
            .unwrap_or(&r.observed_at)
            .parse::<DateTime<Utc>>()
            .ok()?;
        Some((
            if r.is_stale || checked > Utc::now() + chrono::Duration::minutes(1) {
                Health::Delayed
            } else {
                Health::Ready
            },
            Some(checked),
        ))
    } else if id == "mykolaiv_obl" {
        let source = config.bot.region_sources.get(id)?;
        let r = ports
            .collector
            .fetch_region_snapshot(
                id,
                source,
                config.bot.region_affiliations.get(id).map(String::as_str),
                config.requires_city(id),
                &[],
                &config.bot,
                &config.resolved_data_dir(),
            )
            .await
            .ok()?;
        if !r.success {
            return None;
        }
        let root: Value = serde_json::from_str(&r.schedule_json).ok()?;
        if has_groups(root.get("fact")?, now) {
            let checked = root
                .get("checkedAt")?
                .as_str()?
                .parse::<DateTime<Utc>>()
                .ok()?;
            Some((Health::Ready, Some(checked)))
        } else {
            Some((Health::Empty, None))
        }
    } else {
        None
    }
}

async fn collect(ports: &BotPorts, config: &BotRuntimeConfig, state: &StateHandle) -> Vec<Row> {
    let now = Utc::now();
    let snap = state.snapshot();
    state.dashboard.addresses.lock().retain(|id, (time, _)| {
        snap.subscriptions.get(id).is_some_and(|s| s.enabled)
            && now.signed_duration_since(*time).num_minutes() < 30
    });
    drop(snap);
    let ids: Vec<_> = config
        .bot
        .region_sources
        .keys()
        .filter_map(|id| Some((id.clone(), name(id)?)))
        .collect();
    let mut rows = Vec::new();
    for (id, name) in ids {
        let (health, stamp) = tokio::time::timeout(
            Duration::from_secs(if id == "mykolaiv_obl" { 20 } else { 5 }),
            read_region(ports, config, &id, now),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or((Health::Unknown, None));
        if health == Health::Ready {
            recover_region(state, &id, now);
        }
        let mut cache = state.dashboard.last.lock();
        if let Some(time) = stamp {
            cache.insert(id.clone(), time);
        }
        let received = cache.get(&id).copied();
        rows.push(Row {
            name,
            health,
            received,
        });
    }
    rows.sort_by_key(|r| r.name);
    rows
}

fn card(rows: &[Row], now: DateTime<Utc>) -> String {
    let mut body = String::new();
    let local = now.with_timezone(&KYIV_TZ);
    for r in rows {
        let (class, label) = match r.health {
            Health::Ready => ("ok", "Доступний"),
            Health::Delayed => ("wait", "Затримка"),
            Health::Empty => ("off", "Відсутній"),
            Health::Unknown => ("off", "Невідомо"),
        };
        let _ = write!(
            body,
            r#"<div class="row"><span>{}</span><span class="slot {class}">{label}</span>"#,
            r.name
        );
        let when = r.received.map(|v| v.with_timezone(&KYIV_TZ));
        let long = when.is_some_and(|t| t.date_naive() != local.date_naive());
        let time = when.map_or_else(
            || "—".to_owned(),
            |t| {
                t.format(if long { "%d.%m %H:%M" } else { "%H:%M" })
                    .to_string()
            },
        );
        let size = if long { "long" } else { "" };
        let _ = write!(body, r#"<span class="time {size}">{time}</span></div>"#);
    }
    let ok = rows.iter().filter(|r| r.health == Health::Ready).count();
    let summary = if ok == 0 {
        "Немає даних"
    } else if ok == rows.len() {
        "Усе працює"
    } else if rows.iter().any(|r| r.health == Health::Delayed) {
        "Є затримки"
    } else {
        "Частково доступні"
    };
    include_str!("status.html")
        .replace("{{stamp}}", &local.format("%d.%m.%Y · %H:%M").to_string())
        .replace("{{health}}", if ok == rows.len() { "" } else { "warn" })
        .replace("{{summary}}", summary)
        .replace("{{rows}}", &body)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Post {
    id: i32,
    pinned: bool,
}

// Reserve the only send before contacting Telegram. If the response is lost,
// never retry sendPhoto blindly; an operator must reconcile that reservation.
async fn post_record(
    cfg: &BotRuntimeConfig,
    chat: &str,
    topic: i32,
    save: Option<Post>,
) -> BotResult<Option<Post>> {
    let path = cfg.state_db_path();
    let chat = chat.to_owned();
    run_blocking(move || {
        let db = open_rw_create(&path, 5000, true)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS community_status_post (
                chat TEXT NOT NULL, topic INTEGER NOT NULL, message INTEGER NOT NULL,
                pinned INTEGER NOT NULL, PRIMARY KEY(chat,topic))",
        )?;
        if let Some(p) = save {
            if p.id == 0 {
                db.execute(
                    "INSERT INTO community_status_post VALUES(?1,?2,0,0)",
                    params![chat,topic],
                )?;
            } else {
                db.execute(
                    "UPDATE community_status_post SET message=?3,pinned=?4 WHERE chat=?1 AND topic=?2",
                    params![chat,topic,p.id,p.pinned],
                )?;
            }
        }
        Ok(db.query_row(
            "SELECT message,pinned FROM community_status_post WHERE chat=?1 AND topic=?2",
            params![chat,topic],
            |r| Ok(Post {id:r.get(0)?, pinned:r.get(1)?}),
        ).optional()?)
    }).await.map_err(|_| Error::Storage("Community status post".into()))
}

pub(crate) async fn publish(
    ports: &BotPorts,
    cfg: &BotRuntimeConfig,
    state: &StateHandle,
) -> BotResult<()> {
    let forum = ports
        .ops_store
        .load_community_forum_config(&cfg.state_db_path())
        .await?
        .filter(|f| f.updates_thread_id > 0 && f.chat_id.parse::<i64>().is_ok_and(|id| id < 0))
        .ok_or_else(|| Error::Configuration("Missing updates topic".into()))?;
    let rows = collect(ports, cfg, state).await;
    if rows.is_empty() {
        return Err(Error::Configuration("Missing regions".into()));
    }
    let now = Utc::now();
    for row in &rows {
        tracing::info!(region=row.name, status=?row.health, received=?row.received, "Community region status");
    }
    let html = card(&rows, now);
    let png = ports
        .renderer
        .render_status(html, &cfg.bot, &cfg.resolved_data_dir())
        .await?;
    let caption = format!("📡 Статус бота · {} за Києвом\nГрафіки за групами. Фото оновлюється кожні 15 хв. Якщо час на фото відстає більш ніж на 30 хв, дані можуть бути застарілими.",now.with_timezone(&KYIV_TZ).format("%d.%m.%Y %H:%M"));
    update_post(
        ports,
        cfg,
        forum.chat_id,
        forum.updates_thread_id,
        png,
        caption,
    )
    .await
}

async fn update_post(
    ports: &BotPorts,
    cfg: &BotRuntimeConfig,
    chat: String,
    topic: i32,
    png: Vec<u8>,
    caption: String,
) -> BotResult<()> {
    let token = &cfg.bot.bot_token;
    let lane = SendLane::Background;
    let file_name = "status.png".to_owned();
    let mut post = if let Some(p) = post_record(cfg, &chat, topic, None).await? {
        if p.id <= 0 {
            return Err(Error::Storage(
                "Unconfirmed status post. Check topic before retry".into(),
            ));
        }
        let result = ports
            .telegram
            .edit_photo_media(
                token,
                EditPhotoMediaRequest {
                    chat_id: chat.clone(),
                    message_id: p.id,
                    png_bytes: png,
                    file_name,
                    caption,
                    lane,
                },
            )
            .await?;
        if !result.success && !is_message_not_modified(&result) {
            return Err(Error::Telegram("Status edit failed".into()));
        }
        p
    } else {
        post_record(
            cfg,
            &chat,
            topic,
            Some(Post {
                id: 0,
                pinned: false,
            }),
        )
        .await?;
        let result = ports
            .telegram
            .send_photo(
                token,
                SendPhotoRequest {
                    chat_id: chat.clone(),
                    png_bytes: png,
                    file_name,
                    caption,
                    lane,
                    message_thread_id: Some(topic),
                    disable_notification: true,
                    reply_to_message_id: None,
                },
            )
            .await?;
        let id = result
            .message_id
            .filter(|id| result.success && *id > 0)
            .ok_or_else(|| Error::Telegram("Status send failed".into()))?;
        let p = Post { id, pinned: false };
        post_record(cfg, &chat, topic, Some(p)).await?;
        p
    };
    if !post.pinned {
        let result = ports
            .telegram
            .pin_chat_message(token, &chat, post.id, true, lane)
            .await?;
        if !result.success {
            return Err(Error::Telegram("Status pin failed".into()));
        }
        post.pinned = true;
        post_record(cfg, &chat, topic, Some(post)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        state::BotRuntimeState,
        test_doubles::{MockBotHarness, RecordedTelegramCall as Call},
    };
    use dtek_core::{
        models::{DtekDataApiRegionSchedule, SourceSyncRegionState},
        time::local_day_epoch,
    };
    use serde_json::json;

    #[tokio::test]
    async fn dashboard_suppresses_source_alerts_even_for_existing_incidents() -> BotResult<()> {
        use crate::publication::{
            flush_source_sync_alerts, record_subscription_source_failure, ChatCooldownTracker,
            PublishContext,
        };
        let (mut runtime, state) = BotRuntimeState::new();
        let mut cfg = BotRuntimeConfig::default();
        cfg.bot.status_dashboard_enabled = true;
        cfg.bot.admin_user_ids = vec![1001];
        cfg.bot.source_sync_alert_delay_minutes = 0;
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let cooldowns = ChatCooldownTracker::new();
        let ctx = PublishContext::new(
            &ports,
            &state,
            &cfg,
            &cooldowns,
            SendLane::Background,
            Utc::now(),
        );
        record_subscription_source_failure(&ctx, "kyiv", "one", "stale");
        runtime.drain_commands();
        assert!(runtime.persistent.source_sync_regions["kyiv"].is_unavailable);
        assert_eq!(flush_source_sync_alerts(&ctx).await?, 0);
        runtime.drain_commands();
        assert!(runtime.persistent.source_sync_regions["kyiv"]
            .pending_alerts
            .is_empty());
        assert!(harness.telegram.recorded_calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn one_quiet_post_across_restarts() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut cfg = BotRuntimeConfig::default();
        cfg.bot.data_directory = dir.path().to_string_lossy().into_owned();
        let harness = MockBotHarness::new();
        for _ in 0..2 {
            update_post(
                &harness.ports(),
                &cfg,
                "-100".into(),
                17,
                vec![1],
                "ok".into(),
            )
            .await?;
        }
        let calls = harness.telegram.recorded_calls();
        assert!(matches!(calls.as_slice(),[
        Call::SendPhoto{disable_notification:true,thread_id:Some(17),..},
        Call::PinChatMessage{disable_notification:true,message_id:first,..},
        Call::EditPhotoMedia{message_id:second,..}
    ] if first==second && *first>0));
        post_record(
            &cfg,
            "-100",
            18,
            Some(Post {
                id: 0,
                pinned: false,
            }),
        )
        .await?;
        assert!(update_post(
            &harness.ports(),
            &cfg,
            "-100".into(),
            18,
            vec![2],
            "ok".into()
        )
        .await
        .is_err());
        assert_eq!(harness.telegram.recorded_calls().len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn regional_recovery_keeps_emergency_separate_and_private(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut runtime, state) = BotRuntimeState::new();
        let mut cfg = BotRuntimeConfig::default();
        cfg.bot.status_dashboard_enabled = true;
        cfg.bot
            .region_sources
            .insert("kyiv_obl".into(), "local".into());
        cfg.bot
            .region_affiliations
            .insert("kyiv_obl".into(), "DO_NOT_SHOW".into());
        let now = Utc::now();
        let sub = ChannelSubscriptionState {
            subscription_id: "one".into(),
            region_id: "kyiv_obl".into(),
            enabled: true,
            street: "DO_NOT_SHOW".into(),
            last_sync_error: Some(format!(
                "{}stale",
                crate::outage_text::SOURCE_SYNC_ERROR_PREFIX
            )),
            ..Default::default()
        };
        runtime
            .persistent
            .subscriptions
            .insert("one".into(), sub.clone());
        runtime.persistent.source_sync_regions.insert(
            "kyiv_obl".into(),
            SourceSyncRegionState {
                is_unavailable: true,
                failing_subscription_ids: ["one".to_string()].into_iter().collect(),
                ..Default::default()
            },
        );
        runtime.publish_snapshot();
        state.dashboard.observe(
            &sub,
            Some(&DtekAddressLookupResult {
                disposition: Disposition::EmergencyWithoutSchedule,
                ..Default::default()
            }),
            now,
        );
        let harness = MockBotHarness::new();
        let source = "dtek-kyiv-oblast";
        let day = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ).to_string();
        let fact = json!({"data":{day:{"GPV1.1":{"1":"yes"}}}});
        assert!(!has_groups(&json!({"data":{}}), now));
        assert!(!has_groups(&fact, now + chrono::Duration::days(3)));
        for stale in [true, false] {
            harness.data_api.regions.lock().insert(
                source.into(),
                DtekDataApiRegionSchedule {
                    source_id: source.into(),
                    fact: fact.clone(),
                    preset: json!({}),
                    is_stale: stale,
                    observed_at: (now - chrono::Duration::days(2)).to_rfc3339(),
                    last_checked_at: Some(now.to_rfc3339()),
                    ..Default::default()
                },
            );
            let rows = collect(&harness.ports(), &cfg, &state).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].received, Some(now));
            assert_eq!(
                rows[0].health,
                if stale {
                    Health::Delayed
                } else {
                    Health::Ready
                }
            );
            let html = card(&rows, now);
            assert!(
                html.contains("Київська")
                    && !html.contains("DO_NOT_SHOW")
                    && !html.contains("{{")
                    && !html.contains("підпис")
                    && !html.contains("Аварійний")
            );
            runtime.drain_commands();
            assert_eq!(
                runtime.persistent.source_sync_regions["kyiv_obl"].is_unavailable,
                stale
            );
        }
        assert!(runtime.persistent.subscriptions["one"]
            .last_sync_error
            .is_none());
        assert_eq!(
            state.dashboard.addresses.lock()["one"].1,
            Address::Emergency
        );
        assert!(harness.telegram.recorded_calls().is_empty());
        Ok(())
    }
}
