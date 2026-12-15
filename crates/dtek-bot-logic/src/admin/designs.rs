//! Admin panel "Designs" gallery: lists subscriptions using non-standard schedule
//! designs and built-in schedule design presets, renders sample preview PNGs via
//! `DayRendererPort`, and exports custom HTML templates via `send_document`.
//!
//! Ported from `TelegramChannelOutageBotHostedService.AdminDesigns.cs` and
//! `ScheduleImageTemplatePresets`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::rc::Rc;

use chrono::Utc;
use serde_json::{json, Map, Value};
use tracing::warn;

use dtek_core::models::{BotPersistentState, ChannelSubscriptionState, PostAppearanceSettings};
use dtek_core::time::local_day_epoch;

use crate::admin::{
    diagnostic_text, format_admin_timestamp, send_or_edit_inline_keyboard, send_private_text_safe,
    truncate_diagnostic_text, truncate_text_for_message, AdminRuntime, ADMIN_DESIGNS_PAGE_SIZE,
    TELEGRAM_TEXT_SAFE_MAX_LEN,
};
use crate::error::BotResult;
use crate::parsing::{sanitize_for_telegram_html, short_callback_hash};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, SendLane, SendPhotoRequest};
use crate::state::BotRuntimeState;

/// Metadata descriptor for one built-in schedule image design preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignPresetInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

/// Built-in schedule design presets matching `dtek-render` / C# `ScheduleImageTemplatePresets`.
pub const BUILTIN_DESIGN_PRESETS: &[DesignPresetInfo] = &[
    DesignPresetInfo {
        id: "standard",
        label: "Kyiv Digital (стандартний)",
        description: "Стандартний вигляд Kyiv Digital.",
    },
    DesignPresetInfo {
        id: "numeric",
        label: "Kyiv Digital: групи колонками",
        description: "Таблиця з групами по колонках.",
    },
    DesignPresetInfo {
        id: "intervals",
        label: "Kyiv Digital: інтервали відключень",
        description: "Кожен проміжок без світла — одна смуга з часом початку й кінця.",
    },
    DesignPresetInfo {
        id: "minimal",
        label: "Світлий мінімалізм",
        description: "Світлі картки, темно-сині відключення. Групи колонками, години вниз.",
    },
    DesignPresetInfo {
        id: "dark",
        label: "Темний",
        description: "Темне тло, м’ятні години зі світлом та бордові відключення.",
    },
    DesignPresetInfo {
        id: "contrast",
        label: "Високий контраст",
        description: "Великі цифри, чіткі рамки та чорно-біло-жовті стани.",
    },
    DesignPresetInfo {
        id: "compact",
        label: "Компактна таблиця",
        description: "Усі 24 години по горизонталі, групи рядками.",
    },
    DesignPresetInfo {
        id: "bolt",
        label: "Стиль ДТЕК",
        description: "Світла таблиця: години колонками, сірі клітинки з перекресленою блискавкою.",
    },
    DesignPresetInfo {
        id: "clean",
        label: "Шкала доби з інтервалами",
        description: "Добова шкала та години вимкнень для кожної черги.",
    },
    DesignPresetInfo {
        id: "timeline",
        label: "Часові смуги",
        description: "Горизонтальні смуги з кроком 30 хвилин.",
    },
    DesignPresetInfo {
        id: "agenda",
        label: "Список інтервалів",
        description: "Розклад списком без повторення однакових годин.",
    },
    DesignPresetInfo {
        id: "radial",
        label: "Циферблат",
        description: "Кругова діаграма доби (00:00–12:00 та 12:00–24:00).",
    },
    DesignPresetInfo {
        id: "mosaic",
        label: "Мозаїка",
        description: "Мозаїчна сітка станів по годинах.",
    },
];

/// Normalizes a schedule template ID identically to `ScheduleImageTemplates.NormalizeId`.
#[must_use]
pub fn normalize_design_id(id: Option<&str>) -> &'static str {
    let Some(raw) = id else {
        return "standard";
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "numeric" => "numeric",
        "intervals" => "intervals",
        "custom" => "custom",
        "minimal" => "minimal",
        "dark" => "dark",
        "contrast" => "contrast",
        "compact" => "compact",
        "bolt" => "bolt",
        "clean" => "clean",
        "timeline" => "timeline",
        "agenda" => "agenda",
        "radial" | "splitday" => "radial",
        "mosaic" => "mosaic",
        _ => "standard",
    }
}

/// Resolves the Ukrainian display label for a schedule design ID.
#[must_use]
pub fn design_preset_label(id: Option<&str>) -> &'static str {
    let normalized = normalize_design_id(id);
    if normalized == "custom" {
        return "Власний HTML";
    }
    BUILTIN_DESIGN_PRESETS
        .iter()
        .find(|p| p.id == normalized)
        .map_or("Kyiv Digital (стандартний)", |p| p.label)
}

/// Resolves the effective design ID for a subscription (custom without HTML falls back to `"standard"`).
#[must_use]
pub fn admin_design_id(sub: &ChannelSubscriptionState) -> &'static str {
    let id = normalize_design_id(
        sub.post_appearance_settings
            .as_ref()
            .map(|p| p.image_template_id.as_str()),
    );
    let empty_custom = sub
        .post_appearance_settings
        .as_ref()
        .and_then(|p| p.custom_image_template_html.as_deref())
        .is_none_or(|h| h.trim().is_empty());
    if id == "custom" && empty_custom {
        "standard"
    } else {
        id
    }
}

/// Returns all subscriptions using non-standard designs, custom first then most recently updated.
#[must_use]
pub fn admin_design_rows(state: &BotPersistentState) -> Vec<ChannelSubscriptionState> {
    let mut rows: Vec<ChannelSubscriptionState> = state
        .subscriptions
        .values()
        .filter(|sub| admin_design_id(sub) != "standard")
        .cloned()
        .collect();
    rows.sort_by(|a, b| {
        let a_custom = usize::from(admin_design_id(a) != "custom");
        let b_custom = usize::from(admin_design_id(b) != "custom");
        a_custom
            .cmp(&b_custom)
            .then_with(|| b.updated_at_utc.cmp(&a.updated_at_utc))
            .then_with(|| a.subscription_id.cmp(&b.subscription_id))
    });
    rows
}

#[must_use]
pub(crate) fn admin_design_selector(sub: &ChannelSubscriptionState) -> String {
    short_callback_hash(&sub.subscription_id)
}

enum ResolvedDesignTarget {
    Subscription {
        row: Box<ChannelSubscriptionState>,
        return_page: i32,
    },
    Preset {
        preset: DesignPresetInfo,
    },
}

fn try_resolve_design_target(
    state: &BotPersistentState,
    payload: &str,
) -> Option<ResolvedDesignTarget> {
    let mut parts = payload.splitn(2, '|');
    let selector = parts.next()?.trim();
    let return_page = parts
        .next()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);

    if let Some(preset_id) = selector.strip_prefix("preset:") {
        let normalized = normalize_design_id(Some(preset_id));
        if let Some(&preset) = BUILTIN_DESIGN_PRESETS.iter().find(|p| p.id == normalized) {
            return Some(ResolvedDesignTarget::Preset { preset });
        }
    }

    if let Some(row) = state
        .subscriptions
        .values()
        .find(|item| admin_design_selector(item) == selector)
    {
        return Some(ResolvedDesignTarget::Subscription {
            row: Box::new(row.clone()),
            return_page,
        });
    }

    if let Some(&preset) = BUILTIN_DESIGN_PRESETS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(selector))
    {
        return Some(ResolvedDesignTarget::Preset { preset });
    }

    None
}

/// Renders the admin design gallery (`admin:designs:<page>` or `admin:designs:presets`).
pub async fn render_admin_designs(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    payload: &str,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
) -> BotResult<()> {
    let state = ctx.state;
    let ports = ctx.ports;
    let config = ctx.config;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    if payload.trim().eq_ignore_ascii_case("presets") {
        let mut text = String::from("🎨 Вбудовані пресети дизайнів\n\n");
        if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(text, "{}\n", diagnostic_text(Some(n), 300));
        }
        let mut rows: Vec<Vec<InlineButton>> = Vec::new();
        for (idx, preset) in BUILTIN_DESIGN_PRESETS.iter().enumerate() {
            let _ = writeln!(
                text,
                "{}. {} ({})\n   {}",
                idx + 1,
                diagnostic_text(Some(preset.label), 60),
                preset.id,
                diagnostic_text(Some(preset.description), 120)
            );
            rows.push(vec![InlineButton::callback(
                truncate_text_for_message(&format!("{}. {}", idx + 1, preset.label), 48),
                format!("admin:design:preset:{}|0", preset.id),
            )]);
        }
        rows.push(vec![InlineButton::callback(
            "⬅️ До підключень з дизайнами",
            "admin:designs:0",
        )]);
        rows.push(vec![InlineButton::callback("⬅️ Адмінка", "admin:users:0")]);

        let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
        let _ = send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows)
            .await?;
        return Ok(());
    }

    let tz = config.time_zone();
    let (body, rows) = {
        let st = state.borrow();
        let designs = admin_design_rows(&st.persistent);
        let pages = designs.len().div_ceil(ADMIN_DESIGNS_PAGE_SIZE).max(1);
        let page = (payload.trim().parse::<i32>().unwrap_or(0).max(0) as usize).min(pages - 1);

        let mut text = String::from("🎨 Дизайни графіків\n\n");
        if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = writeln!(text, "{}\n", diagnostic_text(Some(n), 300));
        }

        let distinct_users: BTreeSet<i64> = designs.iter().map(|r| r.owner_user_id).collect();
        let _ = writeln!(
            text,
            "Підключень усього: {}; з нестандартним виглядом: {}; користувачів із ними: {}",
            st.persistent.subscriptions.len(),
            designs.len(),
            distinct_users.len()
        );

        let mut counts_by_id: BTreeMap<&'static str, usize> = BTreeMap::new();
        for row in &designs {
            *counts_by_id.entry(admin_design_id(row)).or_insert(0) += 1;
        }
        let mut ordered_counts: Vec<(&'static str, usize)> = counts_by_id.into_iter().collect();
        ordered_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (id, count) in ordered_counts {
            let _ = writeln!(
                text,
                "• {}: {count}",
                diagnostic_text(Some(design_preset_label(Some(id))), 60)
            );
        }
        text.push('\n');

        let mut rows: Vec<Vec<InlineButton>> = Vec::new();
        if designs.is_empty() {
            text.push_str("Усі підключення використовують стандартний вигляд.\n");
        } else {
            let _ = writeln!(text, "Сторінка {}/{pages}\n", page + 1);
            let start = page * ADMIN_DESIGNS_PAGE_SIZE;
            for (offset, row) in designs
                .iter()
                .skip(start)
                .take(ADMIN_DESIGNS_PAGE_SIZE)
                .enumerate()
            {
                let index = start + offset + 1;
                let label = design_preset_label(Some(admin_design_id(row)));
                let _ = writeln!(
                    text,
                    "{index}. {} · user_id: {}",
                    diagnostic_text(Some(label), 60),
                    row.owner_user_id
                );
                let addr_prefix = if row.is_all_groups_subscription {
                    "Обласний графік: "
                } else {
                    "Адреса: "
                };
                let _ = writeln!(
                    text,
                    "   {addr_prefix}{}",
                    diagnostic_text(Some(&row.address_label), 80)
                );
                let chat_name = if row.channel_display_name.trim().is_empty() {
                    row.channel_chat_id.as_str()
                } else {
                    row.channel_display_name.as_str()
                };
                let _ = writeln!(
                    text,
                    "   Чат: {}; змінено: {}",
                    diagnostic_text(Some(chat_name), 60),
                    format_admin_timestamp(Some(row.updated_at_utc), tz)
                );
                rows.push(vec![InlineButton::callback(
                    truncate_text_for_message(
                        &format!("{index}. {label} · {}", row.address_label),
                        48,
                    ),
                    format!("admin:design:{}|{page}", admin_design_selector(row)),
                )]);
            }
        }

        let mut nav = Vec::new();
        if page > 0 {
            nav.push(InlineButton::callback(
                "⬅️",
                format!("admin:designs:{}", page - 1),
            ));
        }
        if page + 1 < pages {
            nav.push(InlineButton::callback(
                "➡️",
                format!("admin:designs:{}", page + 1),
            ));
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
        rows.push(vec![InlineButton::callback(
            "📚 Вбудовані пресети",
            "admin:designs:presets",
        )]);
        rows.push(vec![InlineButton::callback(
            "🔄 Оновити",
            format!("admin:designs:{page}"),
        )]);
        rows.push(vec![InlineButton::callback("⬅️ Адмінка", "admin:users:0")]);

        (
            truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN),
            rows,
        )
    };

    let _ =
        send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows).await?;
    Ok(())
}

/// Renders one subscription design or built-in preset detail card (`admin:design:*`).
pub async fn render_admin_design(
    ctx: crate::admin::AdminContext<'_>,
    chat_id: i64,
    user_id: i64,
    payload: &str,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
) -> BotResult<()> {
    let state = ctx.state;
    let ports = ctx.ports;
    let config = ctx.config;
    if !config.is_admin(user_id) {
        send_private_text_safe(ports, config, chat_id, "Немає доступу до адмінки.").await?;
        return Ok(());
    }

    let resolved = {
        let st = state.borrow();
        try_resolve_design_target(&st.persistent, payload)
    };

    let Some(target) = resolved else {
        let page = payload
            .split_once('|')
            .and_then(|(_, p)| p.trim().parse::<i32>().ok())
            .unwrap_or(0)
            .max(0);
        return render_admin_designs(
            ctx,
            chat_id,
            user_id,
            &page.to_string(),
            edit_message_id,
            Some("Підключення вже немає."),
        )
        .await;
    };

    match target {
        ResolvedDesignTarget::Preset { preset, .. } => {
            let mut text = String::from("🎨 Пресет дизайну\n\n");
            if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
                let _ = writeln!(text, "{}\n", diagnostic_text(Some(n), 300));
            }
            let _ = writeln!(text, "Назва: {}", diagnostic_text(Some(preset.label), 60));
            let _ = writeln!(text, "ID: {}", preset.id);
            let _ = writeln!(
                text,
                "Опис: {}",
                diagnostic_text(Some(preset.description), 200)
            );

            let rows = vec![
                vec![InlineButton::callback(
                    "🖼 Показати приклад",
                    format!("admin:dimg:preset:{}|0", preset.id),
                )],
                vec![InlineButton::callback(
                    "⬅️ До пресетів",
                    "admin:designs:presets",
                )],
                vec![InlineButton::callback("⬅️ До дизайнів", "admin:designs:0")],
            ];
            let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
            let _ =
                send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows)
                    .await?;
            Ok(())
        }
        ResolvedDesignTarget::Subscription { row, return_page } => {
            let id = admin_design_id(&row);
            let tz = config.time_zone();
            let mut text = String::from("🎨 Дизайн підключення\n\n");
            if let Some(n) = notice.map(str::trim).filter(|s| !s.is_empty()) {
                let _ = writeln!(text, "{}\n", diagnostic_text(Some(n), 300));
            }
            let _ = writeln!(
                text,
                "Вигляд: {}",
                diagnostic_text(Some(design_preset_label(Some(id))), 60)
            );
            let _ = writeln!(text, "Користувач: user_id {}", row.owner_user_id);
            let chat_name = if row.channel_display_name.trim().is_empty() {
                row.channel_chat_id.as_str()
            } else {
                row.channel_display_name.as_str()
            };
            let _ = write!(text, "Чат: {}", diagnostic_text(Some(chat_name), 80));
            if let Some(thread) = row
                .message_thread_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let _ = write!(text, " · {}", diagnostic_text(Some(thread), 40));
            }
            text.push('\n');
            let addr_prefix = if row.is_all_groups_subscription {
                "Обласний графік: "
            } else {
                "Адреса: "
            };
            let _ = writeln!(
                text,
                "{addr_prefix}{}",
                diagnostic_text(Some(&row.address_label), 120)
            );
            let _ = writeln!(
                text,
                "Регіон: {}",
                diagnostic_text(Some(&config.region_display_name(&row.region_id)), 60)
            );
            if !row.is_all_groups_subscription {
                if let Some(gk) = row
                    .group_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let label = row
                        .group_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(gk);
                    let _ = writeln!(text, "Група: {}", diagnostic_text(Some(label), 40));
                }
            }
            let _ = writeln!(
                text,
                "Надсилання: {}",
                if row.enabled {
                    "увімкнено"
                } else {
                    "призупинено"
                }
            );
            let _ = writeln!(
                text,
                "Підключення змінено: {}",
                format_admin_timestamp(Some(row.updated_at_utc), tz)
            );

            if id == "custom" {
                if let Some(html) = row
                    .post_appearance_settings
                    .as_ref()
                    .and_then(|p| p.custom_image_template_html.as_deref())
                {
                    let kib = (html.len() as f64 / 1024.0).ceil() as u64;
                    let _ = writeln!(text, "Розмір HTML: {kib} КіБ");
                    if let Err(err) = ports.renderer.validate_custom_html(html) {
                        let _ = writeln!(
                            text,
                            "⚠️ HTML не проходить перевірку, бот малює стандартний вигляд: {}",
                            diagnostic_text(Some(&err), 200)
                        );
                    }
                }
            }

            let appearance = row.post_appearance_settings.as_ref();
            let extras = [
                appearance.and_then(|a| a.header_text.as_deref()),
                appearance.and_then(|a| a.footer_text.as_deref()),
                appearance.and_then(|a| a.custom_address_text.as_deref()),
            ]
            .into_iter()
            .filter(|v| v.is_some_and(|s| !s.trim().is_empty()))
            .count();
            let _ = writeln!(
                text,
                "\nПідписи в пості: {}",
                if extras == 0 {
                    "без власних текстів".to_string()
                } else {
                    format!("власних текстів: {extras}")
                }
            );

            let selector = admin_design_selector(&row);
            let mut rows = vec![vec![InlineButton::callback(
                "🖼 Показати приклад",
                format!("admin:dimg:{selector}|{return_page}"),
            )]];
            if id == "custom" {
                rows.push(vec![InlineButton::callback(
                    "📄 HTML-файл",
                    format!("admin:dhtml:{selector}|{return_page}"),
                )]);
            }
            rows.push(vec![InlineButton::callback(
                "👤 Підключення користувача",
                format!("admin:open:{}|0", row.owner_user_id),
            )]);
            rows.push(vec![InlineButton::callback(
                "⬅️ До дизайнів",
                format!("admin:designs:{return_page}"),
            )]);

            let body = truncate_diagnostic_text(text.trim(), TELEGRAM_TEXT_SAFE_MAX_LEN);
            let _ =
                send_or_edit_inline_keyboard(ports, config, chat_id, edit_message_id, &body, &rows)
                    .await?;
            Ok(())
        }
    }
}

/// Queues a background render job producing a sample schedule PNG for `admin:dimg:*`.
pub fn queue_admin_design_sample(
    state: &Rc<RefCell<BotRuntimeState>>,
    admin: &Rc<RefCell<AdminRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    payload: &str,
) -> Option<String> {
    if !config.is_admin(user_id) {
        return Some("Немає доступу до адмінки.".to_string());
    }

    let resolved = {
        let st = state.borrow();
        try_resolve_design_target(&st.persistent, payload)
    }?;

    let tz = config.time_zone();
    let today = Utc::now().with_timezone(&tz).date_naive();
    let day_epoch = local_day_epoch(today, tz);
    let base_dir = config.resolved_data_dir();

    let (job_key, regional, groups, address, caption, sample_sub) = match resolved {
        ResolvedDesignTarget::Preset { preset, .. } => {
            let sub = ChannelSubscriptionState {
                subscription_id: format!("PRESET_{}", preset.id),
                address_label: "м. Київ, вул. Хрещатик, 1".to_string(),
                group_key: Some("GPV1.1".to_string()),
                post_appearance_settings: Some(PostAppearanceSettings {
                    image_template_id: preset.id.to_string(),
                    ..PostAppearanceSettings::default()
                }),
                ..ChannelSubscriptionState::default()
            };
            let caption = sanitize_for_telegram_html(&format!(
                "Приклад дизайну «{}»\n{}\nДані умовні.",
                preset.label, sub.address_label
            ));
            (
                format!("design:preset:{}", preset.id),
                false,
                vec!["GPV1.1".to_string()],
                sub.address_label.clone(),
                caption,
                sub,
            )
        }
        ResolvedDesignTarget::Subscription { row, .. } => {
            let regional = row.is_all_groups_subscription;
            let groups = if regional || row.group_key.as_deref().is_none_or(|g| g.trim().is_empty())
            {
                (0..12)
                    .map(|i| format!("GPV{}.{}", i / 2 + 1, i % 2 + 1))
                    .collect::<Vec<_>>()
            } else {
                vec![row
                    .group_key
                    .clone()
                    .unwrap_or_else(|| "GPV1.1".to_string())]
            };
            let label = design_preset_label(Some(admin_design_id(&row)));
            let caption = sanitize_for_telegram_html(&format!(
                "Приклад дизайну «{}» · user_id {}\n{}\nДані умовні{}",
                label,
                row.owner_user_id,
                truncate_text_for_message(&row.address_label, 200),
                if regional { ", 12 груп." } else { "." }
            ));
            let key = format!("design:{}", admin_design_selector(&row));
            let addr = row.address_label.clone();
            (key, regional, groups, addr, caption, *row)
        }
    };

    let Some(guard) = admin.borrow().try_acquire_job_key(&job_key) else {
        return Some(
            "Приклад цього дизайну вже малюється або черга адмін-завдань заповнена.".to_string(),
        );
    };

    let sample_json = build_admin_design_sample_json(&groups, day_epoch);
    let bg_ports = ports.clone();
    let bg_config = config.clone();
    let primary_group = groups
        .first()
        .cloned()
        .unwrap_or_else(|| "GPV1.1".to_string());

    let handle = tokio::spawn(async move {
        let _guard = guard;
        if !bg_config.is_admin(user_id) {
            return;
        }
        let render_res = if regional {
            bg_ports
                .renderer
                .render_all_groups(
                    &sample_json,
                    day_epoch,
                    Some(&sample_sub),
                    None,
                    &bg_config.bot,
                    &base_dir,
                )
                .await
        } else {
            bg_ports
                .renderer
                .render_personal(
                    &sample_json,
                    &primary_group,
                    day_epoch,
                    &address,
                    Some(&sample_sub),
                    None,
                    &bg_config.bot,
                    &base_dir,
                )
                .await
        };

        let summary = match render_res {
            Ok(png_bytes) => {
                match bg_ports
                    .telegram
                    .send_photo(
                        &bg_config.bot.bot_token,
                        SendPhotoRequest {
                            chat_id: chat_id.to_string(),
                            png_bytes,
                            file_name: "design-sample.png".to_string(),
                            caption,
                            lane: SendLane::Background,
                            message_thread_id: None,
                            disable_notification: false,
                            reply_to_message_id: None,
                        },
                    )
                    .await
                {
                    Ok(res) if res.success => "Приклад дизайну надіслано.".to_string(),
                    Ok(res) => format!(
                        "Не вдалося надіслати приклад: {}",
                        res.error_text.as_deref().unwrap_or("невідома помилка")
                    ),
                    Err(err) => {
                        warn!(error = %err, "Failed to send admin design sample photo");
                        "Не вдалося надіслати приклад.".to_string()
                    }
                }
            }
            Err(err) => {
                warn!(
                    subscription_id = %sample_sub.subscription_id,
                    error = %err,
                    "Could not render admin design sample"
                );
                "Не вдалося намалювати приклад цього дизайну.".to_string()
            }
        };

        if bg_config.is_admin(user_id) {
            let _ = send_private_text_safe(&bg_ports, &bg_config, chat_id, &summary).await;
        }
    });

    admin.borrow_mut().push_background_job(handle);
    Some("Малюю приклад. Він надійде окремим повідомленням.".to_string())
}

/// Exports a subscription's custom HTML template via `send_document` (`admin:dhtml:*`).
pub async fn send_admin_design_html(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    payload: &str,
) -> BotResult<Option<String>> {
    if !config.is_admin(user_id) {
        return Ok(Some("Немає доступу до адмінки.".to_string()));
    }

    let resolved = {
        let st = state.borrow();
        try_resolve_design_target(&st.persistent, payload)
    };
    let Some(ResolvedDesignTarget::Subscription { row, .. }) = resolved else {
        return Ok(None);
    };

    let html = row
        .post_appearance_settings
        .as_ref()
        .and_then(|p| p.custom_image_template_html.as_deref())
        .unwrap_or("");
    if admin_design_id(&row) != "custom" || html.trim().is_empty() {
        return Ok(Some("У цього підключення немає власного HTML.".to_string()));
    }

    let file_name = format!(
        "design-{}-{}.html",
        row.owner_user_id,
        admin_design_selector(&row)
    );
    let caption = format!(
        "HTML-шаблон · user_id {}\n{}\nЙого можна відкрити в редакторі шаблонів через «Імпорт».",
        row.owner_user_id,
        truncate_text_for_message(&row.address_label, 200)
    );
    let sent = ports
        .telegram
        .send_document(
            &config.bot.bot_token,
            chat_id,
            html.as_bytes().to_vec(),
            &file_name,
            &caption,
            SendLane::Interactive,
        )
        .await?;

    if sent.success {
        Ok(Some("HTML надіслано окремим повідомленням.".to_string()))
    } else {
        Ok(Some(format!(
            "Не вдалося надіслати HTML: {}",
            sent.error_text.as_deref().unwrap_or("невідома помилка")
        )))
    }
}

/// Generates deterministic 48-slot sample schedule JSON matching `AdminDesigns.cs:187-209`.
#[must_use]
pub fn build_admin_design_sample_json(groups: &[String], day_epoch: i64) -> String {
    const PATTERN: [&str; 10] = [
        "no", "no", "no", "no", "maybe", "maybe", "yes", "yes", "yes", "yes",
    ];

    let mut slots = Map::new();
    for idx in 0..48usize {
        let sh = idx / 2;
        let sm = (idx % 2) * 30;
        let eh = idx.div_ceil(2);
        let em = ((idx + 1) % 2) * 30;
        slots.insert(
            (idx + 1).to_string(),
            json!([
                format!("{sh:02}:{sm:02} - {eh:02}:{em:02}"),
                format!("{sh:02}:{sm:02}")
            ]),
        );
    }

    let mut day_groups = Map::new();
    let mut sch_names = Map::new();
    for (number, group) in groups.iter().enumerate() {
        let mut group_slots = Map::new();
        for idx in 0..48usize {
            let state = PATTERN
                .get((idx / 2 + number * 3) % PATTERN.len())
                .copied()
                .unwrap_or("yes");
            group_slots.insert((idx + 1).to_string(), Value::String(state.to_string()));
        }
        day_groups.insert(group.clone(), Value::Object(group_slots));

        let suffix = group.strip_prefix("GPV").unwrap_or(group.as_str());
        sch_names.insert(group.clone(), Value::String(format!("Група {suffix}")));
    }

    let mut data = Map::new();
    data.insert(day_epoch.to_string(), Value::Object(day_groups));

    let payload = json!({
        "fact": {
            "update": Utc::now().format("%d.%m.%Y %H:%M").to_string(),
            "today": day_epoch,
            "data": data,
        },
        "preset": {
            "sch_names": sch_names,
            "time_zone": slots,
            "time_type": {
                "yes": "Є світло",
                "no": "Відключення",
                "maybe": "Можливе відключення"
            }
        }
    });

    payload.to_string()
}
