//! Manage subscriptions UI, callback configuration-fingerprint freshness validation,
//! notification settings, automatic group enablement, manual group advice, saved address
//! edit quota view, and full `manage:*` callback dispatch.
//!
//! Ported from `CallbackFreshness.cs`, `NotificationSettings.cs`, `AutomaticGroup.cs`,
//! `ManualGroupAdvice.cs`, `SavedAddressReuse.cs`, and `HostedService.cs`.

use std::cell::RefCell;
use std::rc::Rc;

use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::Value;

use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    ChannelSubscriptionState, DtekAddressLookupDisposition, DtekDataApiRegionSchedule,
    DtekDataApiSubscription, DtekDataApiUser,
};
use dtek_core::regions::source_id_for_region;

use crate::error::BotResult;
use crate::fingerprints::{data_api_publication_config_fingerprint, data_api_settlement};
use crate::fsm::helpers::{
    answer_callback_query_safe, build_daily_history_messages, build_daily_history_text,
    build_history_txt_file_name, build_manage_chat_display_name, data_api_address_matches,
    data_api_enabled, data_api_to_legacy_lookup, find_owned_subscription_by_selector,
    format_admin_timestamp, format_epoch_dd_mm_yyyy, format_group_value_for_ui,
    has_automatic_group_address, has_hourly_graph, leave_all_groups_mode,
    manage_config_fingerprint_for_sub, prune_daily_change_history, queue_interactive_sync,
    remember_owner_notified_sync_error, resolve_subscription_group_text_for_ui,
    resolve_target_day_epochs_in_schedule, retire_inline_controls, save_state_snapshot,
    send_navigation_failure, send_or_edit_inline_keyboard, send_or_edit_inline_keyboard_result,
    send_private_text_safe, supports_dtek_house_outage_notifications, supports_schedule_reminders,
    truncate_text_for_message, try_build_topic_display_text, try_parse_manage_send_day_payload,
    try_resolve_manage_schedule_day_preview, uses_data_api, webapp_url_for_settings,
    TEMPLATE_EDITOR_SYNC_KIND,
};
use crate::fsm::navigation::{
    close_setup_session, has_saved_addresses_screen, navigate_to_manage_list, navigate_to_settings,
    return_to_main_menu, schedule_count,
};
use crate::fsm::post_appearance::{
    activate_post_appearance_launch, apply_manage_appearance_preset,
    apply_manage_appearance_toggle, prepare_post_appearance_launch, render_manage_post_appearance,
    send_manage_appearance_legacy_webapp, PreparedPostAppearanceLaunch,
};
use crate::fsm::schedule_view::{
    access_issue, day_send_callback, day_send_text, issue_for, quiet_hours_label,
};
use crate::fsm::setup_wizard::{load_region_group_candidates, start_setup};
use crate::outage_text::build_manual_group_label;
use crate::parsing::{
    build_manage_target_payload, compact_manage_selector, is_strict_gpv_key,
    sanitize_for_telegram_html, short_callback_hash, try_parse_manage_group_pick_payload,
    try_parse_manage_show_day_payload, try_parse_manage_target_payload, MAIN_MENU_NEW_BUTTON,
    MAIN_MENU_SAVED_BUTTON, MAIN_MENU_SCHEDULES_BUTTON, MAIN_MENU_SCHEDULE_BUTTON,
    MANAGE_SEND_TO_CHANNEL_BUTTON, MANAGE_SHOW_TODAY_BUTTON, MANAGE_SHOW_TOMORROW_BUTTON,
};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, SendLane, SendTextRequest};
use crate::state::BotRuntimeState;

const CONFIRMATION_MAX_AGE_SECS: i64 = 600;

/// Optional advice shown when a manually picked group lacks a graph while DTEK confirms another.
#[derive(Debug, Clone)]
pub struct ManualGroupScheduleAdvice {
    pub text: String,
    pub buttons: Vec<Vec<InlineButton>>,
}

/// Result of reading a fresh manage toggle/confirmation callback.
#[derive(Debug, Clone)]
pub struct FreshManageCallbackResult {
    pub subscription: Option<ChannelSubscriptionState>,
    pub page: i32,
    pub desired: bool,
    pub fresh: bool,
    pub bound_group: Option<String>,
}

/// Result of reading a fresh `manage:gp:` callback.
#[derive(Debug, Clone)]
pub struct FreshGroupPickResult {
    pub subscription: Option<ChannelSubscriptionState>,
    pub group: String,
    pub page: i32,
    pub fresh: bool,
}

// ── Callback Builders & Freshness Validation (`CallbackFreshness.cs`) ────────

#[must_use]
pub fn manage_state_callback(
    row: &ChannelSubscriptionState,
    action: &str,
    desired: bool,
    page: i32,
) -> String {
    let alias = match action {
        "toggle" => "e",
        "notify_schedule" => "ns",
        "notify_outage" => "no",
        "delete_old_on_update" => "do",
        "dtek_emergency_only" => "de",
        "notify_restoration" => "re",
        "emergency_sound" => "es",
        other => other,
    };
    let bit = if desired { 1 } else { 0 };
    format!(
        "manage:{alias}:{}|{}|{bit}|{}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        manage_config_fingerprint_for_sub(row, action)
    )
}

#[must_use]
pub fn manage_confirmation_callback(
    row: &ChannelSubscriptionState,
    action: &str,
    page: i32,
    now_utc: DateTime<Utc>,
) -> String {
    let issued = now_utc.timestamp();
    let alias = if action == "delete_ok" { "x" } else { "ga" };
    let ctx = format!("{action}:{issued}");
    format!(
        "manage:{alias}:{}|{}|{issued}|{}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        manage_config_fingerprint_for_sub(row, &ctx)
    )
}

#[must_use]
pub fn manage_group_pick_callback(
    row: &ChannelSubscriptionState,
    group: &str,
    page: i32,
) -> String {
    let ctx = format!("group_pick:{group}");
    format!(
        "manage:gp:{}|{group}|{}|{}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        manage_config_fingerprint_for_sub(row, &ctx)
    )
}

#[must_use]
pub fn manage_automatic_group_advice_callback(
    row: &ChannelSubscriptionState,
    group: &str,
    page: i32,
    now_utc: DateTime<Utc>,
) -> String {
    let issued = now_utc.timestamp();
    let ctx = format!("group_auto:{issued}:{group}");
    format!(
        "manage:ga:{}|{}|{issued}|{}|{group}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        manage_config_fingerprint_for_sub(row, &ctx)
    )
}

#[must_use]
pub fn manage_reminder_callback(row: &ChannelSubscriptionState, minutes: i32, page: i32) -> String {
    let normalized = ChannelSubscriptionState::normalize_reminder_minutes(minutes);
    let ctx = format!("reminder_minutes:{normalized}");
    format!(
        "manage:rc:{}|{}|{normalized}|{}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        manage_config_fingerprint_for_sub(row, &ctx)
    )
}

#[must_use]
pub fn try_read_fresh_group_pick(
    state: &BotRuntimeState,
    user_id: i64,
    payload: &str,
) -> FreshGroupPickResult {
    let parts: Vec<&str> = payload.split('|').collect();
    let head = parts.iter().take(3).copied().collect::<Vec<_>>().join("|");
    let Some((selector, group, page)) = try_parse_manage_group_pick_payload(&head) else {
        return FreshGroupPickResult {
            subscription: None,
            group: String::new(),
            page: 0,
            fresh: false,
        };
    };
    let Some(owned) = find_owned_subscription_by_selector(state, user_id, &selector) else {
        return FreshGroupPickResult {
            subscription: None,
            group,
            page,
            fresh: false,
        };
    };
    let expected = manage_config_fingerprint_for_sub(&owned, &format!("group_pick:{group}"));
    let fresh = parts.len() == 4 && parts.get(3).copied() == Some(expected.as_str());
    FreshGroupPickResult {
        subscription: Some(owned),
        group,
        page,
        fresh,
    }
}

#[must_use]
pub fn try_read_owned_fresh_manage_callback(
    state: &BotRuntimeState,
    user_id: i64,
    action: &str,
    payload: &str,
    confirmation: bool,
    now_utc: DateTime<Utc>,
) -> FreshManageCallbackResult {
    let pieces: Vec<&str> = payload.split('|').collect();
    let Some(first) = pieces.first() else {
        return FreshManageCallbackResult {
            subscription: None,
            page: 0,
            desired: false,
            fresh: false,
            bound_group: None,
        };
    };
    let Some(owned) = find_owned_subscription_by_selector(state, user_id, first) else {
        return FreshManageCallbackResult {
            subscription: None,
            page: 0,
            desired: false,
            fresh: false,
            bound_group: None,
        };
    };

    let page = match pieces.get(1) {
        Some(p) => match p.parse::<i32>() {
            Ok(v) if v >= 0 => v,
            _ => {
                return FreshManageCallbackResult {
                    subscription: Some(owned),
                    page: 0,
                    desired: false,
                    fresh: false,
                    bound_group: None,
                };
            }
        },
        None => 0,
    };

    let bound_group = if confirmation && action == "group_auto" && pieces.len() == 5 {
        pieces.get(4).map(|s| (*s).to_string())
    } else {
        None
    };

    if pieces.len() != 4 && bound_group.is_none() {
        return FreshManageCallbackResult {
            subscription: Some(owned),
            page,
            desired: false,
            fresh: false,
            bound_group: None,
        };
    }

    if let Some(ref bg) = bound_group {
        if !is_strict_gpv_key(bg) {
            return FreshManageCallbackResult {
                subscription: Some(owned),
                page,
                desired: false,
                fresh: false,
                bound_group: None,
            };
        }
    }

    let (Some(&piece2), Some(&piece3)) = (pieces.get(2), pieces.get(3)) else {
        return FreshManageCallbackResult {
            subscription: Some(owned),
            page,
            desired: false,
            fresh: false,
            bound_group: None,
        };
    };

    let mut context = action.to_string();
    let mut desired = false;
    if confirmation {
        let Ok(issued) = piece2.parse::<i64>() else {
            return FreshManageCallbackResult {
                subscription: Some(owned),
                page,
                desired: false,
                fresh: false,
                bound_group,
            };
        };
        let age = now_utc.timestamp() - issued;
        if !(0..=CONFIRMATION_MAX_AGE_SECS).contains(&age) {
            return FreshManageCallbackResult {
                subscription: Some(owned),
                page,
                desired: false,
                fresh: false,
                bound_group,
            };
        }
        context.push(':');
        context.push_str(&issued.to_string());
        if let Some(ref bg) = bound_group {
            context.push(':');
            context.push_str(bg);
        }
    } else {
        match piece2 {
            "0" => desired = false,
            "1" => desired = true,
            _ => {
                return FreshManageCallbackResult {
                    subscription: Some(owned),
                    page,
                    desired: false,
                    fresh: false,
                    bound_group: None,
                };
            }
        }
    }

    let expected = manage_config_fingerprint_for_sub(&owned, &context);
    let fresh = piece3 == expected;
    FreshManageCallbackResult {
        subscription: Some(owned),
        page,
        desired,
        fresh,
        bound_group,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# RefreshStaleManageCallbackAsync signature"
)]
pub async fn refresh_stale_manage_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    message_id: Option<i32>,
    subscription: Option<&ChannelSubscriptionState>,
    page: i32,
) -> BotResult<()> {
    const NOTICE: &str = "Картка вже змінилася. Перевірте актуальні налаштування та повторіть дію.";
    if let Some(sub) = subscription {
        render_manage_chat_actions(
            state,
            ports,
            config,
            chat_id,
            sub,
            message_id,
            Some(NOTICE),
            page,
        )
        .await?;
    } else {
        let _ = render_legacy_manage_list(
            state,
            ports,
            config,
            chat_id,
            user_id,
            page,
            message_id,
            Some("Підключення вже видалено або воно недоступне."),
        )
        .await?;
    }
    Ok(())
}

// ── Notification Settings Text & Rows (`NotificationSettings.cs`) ────────────

pub fn append_detailed_notification_settings_text(
    text: &mut String,
    sub: &ChannelSubscriptionState,
) {
    if supports_schedule_reminders(sub) {
        if matches!(sub.reminder_minutes, 15 | 30) {
            text.push_str(&format!(
                "Нагадування перед вимкненням за графіком: за {} хв.\n",
                sub.reminder_minutes
            ));
        } else {
            text.push_str("Нагадування перед вимкненням за графіком: вимкнено\n");
        }
    }
    if !supports_dtek_house_outage_notifications(sub) || !sub.notify_on_outage_info_changes {
        return;
    }
    let kind_text = if sub.dtek_outage_emergency_only {
        "лише аварійні (без стабілізаційних і планових)"
    } else {
        "усі (аварійні, стабілізаційні, планові)"
    };
    text.push_str(&format!("Повідомлення ДТЕК: {kind_text}\n"));
    let rest_text = if sub.notify_on_restoration_time_changes {
        "сповіщувати"
    } else {
        "не сповіщувати"
    };
    text.push_str(&format!(
        "Зміна орієнтовного часу відновлення: {rest_text}\n"
    ));
}

fn add_detailed_notification_settings_rows(
    rows: &mut Vec<Vec<InlineButton>>,
    sub: &ChannelSubscriptionState,
    page: i32,
) {
    if supports_schedule_reminders(sub) {
        let schedule_row_idx = rows.iter().position(|row| {
            row.iter()
                .any(|btn| matches!(btn, InlineButton::Callback { data, .. } if data.starts_with("manage:ns:")))
        });
        let reminder_row: Vec<InlineButton> = [0, 15, 30]
            .into_iter()
            .map(|mins| {
                let prefix = if sub.reminder_minutes == mins {
                    "✓ "
                } else {
                    ""
                };
                let label = if mins == 0 {
                    format!("{prefix}Без нагадувань")
                } else {
                    format!("{prefix}За {mins} хв")
                };
                InlineButton::callback(label, manage_reminder_callback(sub, mins, page))
            })
            .collect();
        let insert_at = schedule_row_idx.map(|i| i + 1).unwrap_or(rows.len());
        rows.insert(insert_at, reminder_row);
    }

    if !supports_dtek_house_outage_notifications(sub) || !sub.notify_on_outage_info_changes {
        return;
    }

    let outage_row_idx = rows.iter().position(|row| {
        row.iter()
            .any(|btn| matches!(btn, InlineButton::Callback { data, .. } if data.starts_with("manage:no:")))
    });
    let insert_at = outage_row_idx.map(|i| i + 1).unwrap_or(rows.len());
    let kind_row: Vec<InlineButton> = [false, true]
        .into_iter()
        .map(|emergency_only| {
            let prefix = if sub.dtek_outage_emergency_only == emergency_only {
                "✓ "
            } else {
                ""
            };
            let label = if emergency_only {
                format!("{prefix}ДТЕК: аварійні")
            } else {
                format!("{prefix}ДТЕК: усі")
            };
            InlineButton::callback(
                label,
                manage_state_callback(sub, "dtek_emergency_only", emergency_only, page),
            )
        })
        .collect();
    let rest_row = vec![InlineButton::callback(
        if sub.notify_on_restoration_time_changes {
            "🔔 Час відновлення: увімкнено"
        } else {
            "🔕 Час відновлення: вимкнено"
        },
        manage_state_callback(
            sub,
            "notify_restoration",
            !sub.notify_on_restoration_time_changes,
            page,
        ),
    )];
    rows.insert(insert_at, kind_row);
    rows.insert(insert_at + 1, rest_row);
    let sound = sub
        .post_appearance_settings
        .as_ref()
        .is_none_or(|s| s.emergency_sound_enabled);
    rows.insert(
        insert_at + 2,
        vec![InlineButton::callback(
            if sound {
                "🔔 Аварії зі звуком поза тихими годинами"
            } else {
                "🔕 Аварії завжди без звуку"
            },
            manage_state_callback(sub, "emergency_sound", !sound, page),
        )],
    );
}

// ── Automatic Group (`AutomaticGroup.cs`) ────────────────────────────────────

fn automatic_group_validation_fingerprint(local: &ChannelSubscriptionState) -> String {
    let payload = serde_json::json!({
        "Configuration": manage_config_fingerprint_for_sub(local, "automatic_group"),
        "LastConfirmedGroupKey": local.last_confirmed_group_key,
        "LastConfirmedLineCount": local.last_confirmed_line_count,
        "LineSelectionNeedsConfirmation": local.line_selection_needs_confirmation,
    });
    short_callback_hash(&payload.to_string())
}

/// Switches a subscription from manual group back to automatic detection (`AutomaticGroup.cs:15-124`).
pub async fn enable_automatic_group(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    subscription_id: &str,
    proposed_group: Option<&str>,
) -> String {
    let Some(local) = state
        .borrow()
        .persistent
        .subscriptions
        .get(subscription_id)
        .cloned()
    else {
        return "Підключення не знайдено або доступ втрачено.".to_string();
    };

    if !has_automatic_group_address(&local) {
        return "Для автовизначення потрібна адреса будинку. Вибрану групу залишено без змін."
            .to_string();
    }
    if local
        .manual_group_key
        .as_deref()
        .is_none_or(|g| g.trim().is_empty())
    {
        return "Автовизначення вже увімкнено.".to_string();
    }
    if !local.enabled {
        return "Спочатку відновіть надсилання в цей чат. Вибрану групу залишено без змін."
            .to_string();
    }

    let fingerprint = automatic_group_validation_fingerprint(&local);
    let use_api = uses_data_api(ports, config, &local.region_id);
    let mut confirmed_lookup = None;

    if use_api {
        let Some(api) = &ports.data_api else {
            return "Не вдалося підтвердити збережену адресу. Ручна група залишається без змін."
                .to_string();
        };
        let expected_binding = state
            .borrow()
            .data_api_saved_bindings
            .get(&local.subscription_id)
            .cloned();
        let Some(binding) = expected_binding else {
            return "Не вдалося підтвердити збережену адресу. Ручна група залишається без змін."
                .to_string();
        };
        if binding.telegram_user_id != local.owner_user_id {
            return "Не вдалося підтвердити збережену адресу. Ручна група залишається без змін."
                .to_string();
        }
        let Ok(page) = api.get_subscriptions(local.owner_user_id, 0, 100).await else {
            return "Не вдалося підтвердити або зберегти зміну. Ручна група залишається без змін; спробуйте пізніше."
                .to_string();
        };
        if page
            .user
            .telegram_blocked_at
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
        {
            return "Дані адреси зараз не підтверджені або відстеження призупинено. Ручна група залишається без змін."
                .to_string();
        }
        let personal = page.subscriptions.iter().find(|row| {
            row.id == binding.user_subscription_id && data_api_address_matches(&local, row)
        });
        let Some(personal) = personal else {
            return "Дані адреси зараз не підтверджені або відстеження призупинено. Ручна група залишається без змін."
                .to_string();
        };
        if !personal.enabled
            || !personal.monitoring_active
            || personal.is_stale
            || personal.data_status.as_ref().map(|s| s.status.as_str()) != Some("current")
        {
            return "Дані адреси зараз не підтверджені або відстеження призупинено. Ручна група залишається без змін."
                .to_string();
        }
        let lookup = data_api_to_legacy_lookup(personal, Some(&local.selected_line_id));
        if !lookup.success
            || lookup.disposition != DtekAddressLookupDisposition::Normal
            || lookup
                .group_key
                .as_deref()
                .is_none_or(|g| g.trim().is_empty())
        {
            return "Не вдалося однозначно підтвердити групу вибраної лінії. Перевірте лінію в налаштуваннях адреси; ручна група залишається без змін."
                .to_string();
        }
        if let (Some(prop), Some(conf_group)) = (proposed_group, lookup.group_key.as_deref()) {
            if !prop.eq_ignore_ascii_case(conf_group) {
                return "ДТЕК уже підтверджує іншу групу. Перевірте оновлену пропозицію; ручна група залишається без змін."
                    .to_string();
            }
        }
        let Ok(region) = api.get_region(&personal.source_id).await else {
            return "Графік підтвердженої групи поки недоступний. Ручна група залишається без змін."
                .to_string();
        };
        let schedule = serde_json::json!({ "fact": region.fact, "preset": region.preset });
        let conf_group = lookup.group_key.as_deref().unwrap_or("");
        let has_graph = !region.is_stale
            && region.source_id == personal.source_id
            && resolve_target_day_epochs_in_schedule(&schedule, config.time_zone(), Utc::now())
                .into_iter()
                .any(|day| {
                    region
                        .fact
                        .get("data")
                        .and_then(|d| d.get(day.to_string()))
                        .is_some_and(|hours| has_hourly_graph(hours, conf_group))
                });
        if !has_graph {
            return "Графік підтвердженої групи поки недоступний. Ручна група залишається без змін."
                .to_string();
        }
        confirmed_lookup = Some(lookup);
    }

    // Re-check freshness before committing!
    let prev_sub = {
        let mut s = state.borrow_mut();
        let Some(current) = s.persistent.subscriptions.get_mut(subscription_id) else {
            return "Налаштування вже змінилися. Оновіть картку й повторіть дію.".to_string();
        };
        if !current.enabled || automatic_group_validation_fingerprint(current) != fingerprint {
            return "Налаштування вже змінилися. Оновіть картку й повторіть дію.".to_string();
        }
        let saved = current.clone();
        current.manual_group_key = None;
        if let Some(ref confirmed) = confirmed_lookup {
            if let Some(ref line_id) = confirmed.line_id {
                if !line_id.trim().is_empty() {
                    current.selected_line_id = line_id.clone();
                }
            }
            current.last_confirmed_group_key = confirmed.group_key.clone();
            current.last_confirmed_line_count = confirmed.line_count;
            current.line_selection_needs_confirmation = false;
        }
        current.updated_at_utc = Utc::now();
        let new_fp = data_api_publication_config_fingerprint(
            &current.subscription_id,
            current.owner_user_id,
            &current.region_id,
            &current.city,
            &current.street,
            &current.house,
            current.manual_group_key.as_deref(),
            current.is_all_groups_subscription,
        );
        let prev_cutover = s.data_api_binding_cutovers.get(subscription_id).cloned();
        let cutover_persist = prev_cutover
            .as_ref()
            .filter(|c| c.activated_at_utc.is_some())
            .and_then(|c| {
                let cp = s.data_api_checkpoint.clone()?;
                let b = s.data_api_saved_bindings.get(subscription_id).cloned()?;
                Some((cp, b, new_fp.clone(), c.parity.clone(), c.last_checked_at_utc))
            });
        if let Some(cutover) = s.data_api_binding_cutovers.get_mut(subscription_id) {
            cutover.configuration_fingerprint = new_fp;
        }
        s.state_dirty = true;
        s.publish_routing_snapshot();
        (saved, prev_cutover, cutover_persist)
    };
    let (prev_sub, prev_cutover, cutover_persist) = prev_sub;

    if save_state_snapshot(state, ports, config).await.is_err() {
        let mut s = state.borrow_mut();
        s.persistent
            .subscriptions
            .insert(subscription_id.to_string(), prev_sub);
        if let Some(prev_c) = prev_cutover {
            s.data_api_binding_cutovers
                .insert(subscription_id.to_string(), prev_c);
        }
        s.state_dirty = true;
        s.publish_snapshot();
        s.publish_routing_snapshot();
        return "Не вдалося підтвердити або зберегти зміну. Ручна група залишається без змін; спробуйте пізніше."
            .to_string();
    }

    if let Some((checkpoint, binding, new_fp, parity, prev_checked_at)) = cutover_persist {
        let now_utc = Utc::now().max(prev_checked_at);
        let readiness_saved = ports
            .data_api_store
            .save_binding_readiness(
                &config.state_db_path(),
                &checkpoint.api_base_url,
                &binding,
                &new_fp,
                true,
                "manual_group_disabled",
                &parity,
                now_utc,
            )
            .await
            .unwrap_or(false);
        if readiness_saved {
            if let Ok(Some(updated_cutover)) = ports
                .data_api_store
                .activate_binding(
                    &config.state_db_path(),
                    &checkpoint,
                    &binding,
                    &new_fp,
                    now_utc,
                )
                .await
            {
                let mut s = state.borrow_mut();
                s.data_api_binding_cutovers
                    .insert(subscription_id.to_string(), updated_cutover);
                s.publish_routing_snapshot();
            }
        }
    }

    let _ = queue_interactive_sync(
        state,
        ports,
        config,
        local.owner_user_id,
        local.owner_user_id,
        Some(&local.subscription_id),
        false,
        "group_auto",
    )
    .await;

    "Автовизначення увімкнено. Перевірку додано до черги; повідомлю актуальну групу та результат оновлення графіка."
        .to_string()
}

// ── Manual Group Schedule Advice (`ManualGroupAdvice.cs`) ────────────────────

#[must_use]
pub fn build_manual_group_schedule_advice(
    local: &ChannelSubscriptionState,
    region: &DtekDataApiRegionSchedule,
    personal: &DtekDataApiSubscription,
    tz: Tz,
    now_utc: DateTime<Utc>,
    return_list_page: i32,
) -> Option<ManualGroupScheduleAdvice> {
    let manual = local.manual_group_key.as_deref()?.trim();
    if !local.enabled
        || local.is_all_groups_subscription
        || local.subscription_id.trim().is_empty()
        || !is_strict_gpv_key(manual)
        || region.is_stale
        || personal.is_stale
        || !personal.enabled
        || !personal.monitoring_active
        || personal.data_status.as_ref().map(|s| s.status.as_str()) != Some("current")
        || !data_api_address_matches(local, personal)
        || region.source_id != personal.source_id
        || !region.fact.is_object()
        || !region.preset.is_object()
    {
        return None;
    }

    let confirmed = data_api_to_legacy_lookup(personal, Some(&local.selected_line_id));
    let confirmed_group = confirmed.group_key.as_deref()?.trim();
    if !confirmed.success
        || confirmed.disposition != DtekAddressLookupDisposition::Normal
        || !is_strict_gpv_key(confirmed_group)
        || manual.eq_ignore_ascii_case(confirmed_group)
    {
        return None;
    }

    let data = region.fact.get("data")?.as_object()?;
    let schedule = serde_json::json!({ "fact": region.fact, "preset": region.preset });
    let now_local = now_utc.with_timezone(&tz);
    let today = now_local.date_naive();
    let tomorrow = today.succ_opt();

    let mut days: Vec<&Value> = Vec::new();
    for (k, v) in data {
        let Ok(epoch) = k.parse::<i64>() else {
            continue;
        };
        if !v.is_object() {
            continue;
        }
        let Some(dt) = DateTime::<Utc>::from_timestamp(epoch, 0) else {
            continue;
        };
        let local_day = dt.with_timezone(&tz);
        if local_day.hour() != 0 || local_day.minute() != 0 || local_day.second() != 0 {
            continue;
        }
        let d = local_day.date_naive();
        if d != today && Some(d) != tomorrow {
            continue;
        }
        if d > today
            && now_local.hour() < 23
            && !ScheduleCaptionBuilder::any_group_has_outages_for_day(&schedule, epoch)
        {
            continue;
        }
        days.push(v);
    }

    if days.is_empty()
        || days.iter().any(|day| has_hourly_graph(day, manual))
        || !days
            .iter()
            .any(|day| has_hourly_graph(day, confirmed_group))
    {
        return None;
    }

    let callback =
        manage_automatic_group_advice_callback(local, confirmed_group, return_list_page, now_utc);
    if callback.len() > 64
        || local.subscription_id.chars().any(char::is_control)
        || local.subscription_id.contains('|')
    {
        return None;
    }

    let selected = manual.strip_prefix("GPV").unwrap_or(manual);
    let available = confirmed_group
        .strip_prefix("GPV")
        .unwrap_or(confirmed_group);
    Some(ManualGroupScheduleAdvice {
        text: format!(
            "Для обраної вручну групи {selected} графіка поки немає.\n\
Для цього будинку ДТЕК підтверджує групу {available} — її графік уже доступний."
        ),
        buttons: vec![vec![InlineButton::callback(
            format!("♻️ Автовизначення: група {available}"),
            callback,
        )]],
    })
}

pub async fn get_manual_group_schedule_advice(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    local: &ChannelSubscriptionState,
    return_list_page: i32,
) -> Option<ManualGroupScheduleAdvice> {
    if !local.enabled
        || !has_automatic_group_address(local)
        || !uses_data_api(ports, config, &local.region_id)
        || local
            .manual_group_key
            .as_deref()
            .is_none_or(|g| g.trim().is_empty())
    {
        return None;
    }
    let api = ports.data_api.as_ref()?;
    let binding = state
        .borrow()
        .data_api_saved_bindings
        .get(&local.subscription_id)
        .cloned()?;
    let personal = api
        .get_subscription(local.owner_user_id, binding.user_subscription_id)
        .await
        .ok()?;
    let source = source_id_for_region(&local.region_id)?;
    let region = api.get_region(source).await.ok()?;
    build_manual_group_schedule_advice(
        local,
        &region,
        &personal,
        config.time_zone(),
        Utc::now(),
        return_list_page,
    )
}

// ── Saved Address Reuse Quota View (`SavedAddressReuse.cs`) ──────────────────

fn is_reusable_publication_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.chars().any(|c| c.is_control() || matches!(c, '|' | ':'))
}

#[must_use]
pub fn saved_address_reuse_callback(
    local: &ChannelSubscriptionState,
    address_id: Option<i64>,
    page: i32,
) -> String {
    let sel = compact_manage_selector(&local.subscription_id);
    let p = page.max(0);
    let fp = manage_config_fingerprint_for_sub(local, "reuse");
    match address_id {
        None => format!("shared:rl:{sel}|{p}|{fp}"),
        Some(aid) => format!("shared:rs:{sel}|{aid}|{p}|{fp}"),
    }
}

#[must_use]
pub fn build_address_edit_quota_view(
    editing: &ChannelSubscriptionState,
    user: &DtekDataApiUser,
    return_list_page: i32,
) -> (String, Vec<Vec<InlineButton>>) {
    let normalized_page = return_list_page.max(0);
    let full = user.address_count >= user.address_limit;
    let tail = if !user.enabled {
        "Обліковий запис вимкнено адміністратором."
    } else if full {
        "Для нової адреси немає вільного місця. Оберіть збережену адресу або видаліть непотрібну в розділі «Збережені адреси»."
    } else {
        "Нова адреса займе ще одне місце. Збережену можна використати повторно."
    };
    let text = format!(
        "Зміна адреси для чату\n\nЧат: {}\nВикористано адрес: {}/{}.\n\n\
Зміниться адреса лише цього чату. Попередня адреса залишиться збереженою. {tail}",
        sanitize_for_telegram_html(&build_manage_chat_display_name(editing)),
        user.address_count,
        user.address_limit
    );
    let mut buttons = Vec::new();
    let reuse = saved_address_reuse_callback(editing, None, normalized_page);
    if user.enabled && is_reusable_publication_id(&editing.subscription_id) && reuse.len() <= 64 {
        buttons.push(vec![InlineButton::callback(
            "📋 Обрати збережену адресу",
            reuse,
        )]);
    }
    buttons.push(vec![InlineButton::callback(
        MAIN_MENU_SAVED_BUTTON,
        "shared:list:0",
    )]);
    buttons.push(vec![InlineButton::callback(
        "⬅️ До налаштувань",
        format!(
            "manage:open:{}",
            build_manage_target_payload(&editing.subscription_id, normalized_page)
        ),
    )]);
    (text, buttons)
}

pub async fn try_prepare_owned_address_edit(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    editing: &ChannelSubscriptionState,
    return_list_page: i32,
) -> BotResult<bool> {
    if chat_id != user_id || user_id <= 0 {
        return Ok(true);
    }
    let Some(api) = &ports.data_api else {
        return Ok(false);
    };
    match api.get_user(user_id).await {
        Ok(user) => {
            let (text, buttons) = build_address_edit_quota_view(editing, &user, return_list_page);
            let shown =
                send_or_edit_inline_keyboard(state, ports, config, chat_id, None, &text, &buttons)
                    .await?;
            let blocked = !user.enabled || user.address_count >= user.address_limit;
            if shown && blocked {
                close_setup_session(state, ports, config, chat_id, user_id, 0, false).await?;
            }
            Ok(!shown || blocked)
        }
        Err(crate::error::BotLogicError::DataApi {
            status_code: Some(404),
            ..
        }) => {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                chat_id,
                "Адреса зміниться лише для цього чату. Попередня залишиться в розділі «Збережені адреси».",
                false,
            )
            .await?;
            Ok(false)
        }
        Err(_) => {
            send_navigation_failure(
                state,
                ports,
                config,
                chat_id,
                "Не вдалося перевірити ліміт для зміни адреси. Спробуйте пізніше. Поточна адреса та надсилання графіків не змінені.",
            )
            .await?;
            Ok(true)
        }
    }
}

// ── Manage Views (`HostedService.cs:10834-11362`) ────────────────────────────

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
pub async fn render_legacy_manage_list(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    requested_page_index: i32,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
) -> BotResult<bool> {
    // Old messages and unavailable targets lead back to the single schedule picker.
    let count = schedule_count(&state.borrow(), user_id);
    let text = notice
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if count == 0 {
            "Додайте графік за адресою або групою."
        } else {
            "Відкрийте графік, щоб змінити його налаштування."
        });
    let mut rows = Vec::new();
    if count > 0 {
        rows.push(vec![InlineButton::callback(
            if count == 1 {
                MAIN_MENU_SCHEDULE_BUTTON
            } else {
                MAIN_MENU_SCHEDULES_BUTTON
            },
            format!("manage:schedules:{}", requested_page_index.max(0)),
        )]);
    }
    rows.push(vec![InlineButton::callback(
        MAIN_MENU_NEW_BUTTON,
        "manage:new:0",
    )]);
    if has_saved_addresses_screen(&state.borrow(), ports, config) {
        rows.push(vec![InlineButton::callback(
            MAIN_MENU_SAVED_BUTTON,
            "shared:list:0",
        )]);
    }
    rows.push(vec![InlineButton::callback(
        "🏠 Головне меню",
        "manage:menu:0",
    )]);

    send_or_edit_inline_keyboard(
        state,
        ports,
        config,
        chat_id,
        edit_message_id,
        &sanitize_for_telegram_html(text),
        &rows,
    )
    .await
}

async fn show_schedule_notice(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    edit_message_id: Option<i32>,
    target: &str,
    notice: &str,
) -> BotResult<()> {
    let rows = vec![vec![InlineButton::callback(
        "⬅️ До графіка",
        format!("manage:schedule:{target}"),
    )]];
    send_or_edit_inline_keyboard(
        state,
        ports,
        config,
        chat_id,
        edit_message_id,
        &sanitize_for_telegram_html(notice),
        &rows,
    )
    .await?;
    Ok(())
}

/// A schedule page and the shared-address list have independent pagination. A direct bind
/// starts at page zero and is offered only for this bot's exact, owned address mapping.
fn shared_chat_target(
    state: &BotRuntimeState,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    sub: &ChannelSubscriptionState,
) -> Option<String> {
    if !data_api_enabled(ports, config) || !has_automatic_group_address(sub) {
        return None;
    }
    let routing = crate::data_api::DataApiRoutingState::from_runtime(state, config);
    if !crate::data_api::is_data_api_personal_address(config, &routing, sub) {
        return None;
    }
    let binding = routing.find_saved_binding(&sub.subscription_id)?;
    (routing.bot_id > 0
        && binding.bot_id == routing.bot_id
        && binding
            .legacy_subscription_id
            .eq_ignore_ascii_case(&sub.subscription_id)
        && binding.telegram_user_id == sub.owner_user_id
        && binding.user_subscription_id > 0
        && source_id_for_region(&sub.region_id) == Some(binding.source_id.as_str())
        && data_api_settlement(&sub.region_id, &sub.city) == binding.settlement
        && sub.street == binding.street
        && sub.house == binding.building)
        .then(|| format!("shared:bind:{}|0", binding.user_subscription_id))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
pub async fn render_manage_chat_actions(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    subscription: &ChannelSubscriptionState,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
    return_list_page: i32,
) -> BotResult<()> {
    let show_advanced = {
        let s = state.borrow();
        s.expanded_manage_settings
            .get(&subscription.owner_user_id)
            .is_some_and(|id| id == &subscription.subscription_id)
    };
    render_manage_chat_actions_core(
        state,
        ports,
        config,
        chat_id,
        subscription,
        edit_message_id,
        notice,
        return_list_page,
        show_advanced,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
pub async fn render_manage_chat_actions_core(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    subscription: &ChannelSubscriptionState,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
    return_list_page: i32,
    show_advanced: bool,
) -> BotResult<()> {
    let normalized_page = return_list_page.max(0);
    let manage_target = build_manage_target_payload(&subscription.subscription_id, normalized_page);
    let mut group_text = resolve_subscription_group_text_for_ui(subscription, "невідома");
    if !subscription.is_all_groups_subscription {
        group_text.insert_str(0, "Група ");
    }
    let manual_group_advice =
        get_manual_group_schedule_advice(state, ports, config, subscription, normalized_page).await;

    let mut text = String::from(if show_advanced {
        "⚙️ <b>Сповіщення та інші дії</b>\n"
    } else {
        "⚙️ <b>Налаштування графіка</b>\n"
    });
    if let Some(n) = notice.map(str::trim).filter(|v| !v.is_empty()) {
        text.push_str(&sanitize_for_telegram_html(n));
        text.push('\n');
    }
    let topic = try_build_topic_display_text(subscription)
        .map(|name| format!(" · {}", sanitize_for_telegram_html(&name)))
        .unwrap_or_default();
    text.push_str(&format!(
        "\n📍 {}\n🔌 {}\n💬 {}{topic}\n",
        sanitize_for_telegram_html(super::schedule_view::overview_address(subscription)),
        sanitize_for_telegram_html(&group_text),
        sanitize_for_telegram_html(&build_manage_chat_display_name(subscription)),
    ));
    if !subscription.enabled {
        text.push_str("⏸ Надсилання на паузі.\n");
    }
    if let Some(issue) = issue_for(subscription) {
        text.push_str(&format!("\n⚠️ {issue}\n"));
    }
    if let Some(hours) = quiet_hours_label(&state.borrow(), &subscription.channel_chat_id) {
        text.push_str(&format!("\n🔕 Увесь чат без звуку {hours}.\n"));
    }
    if let Some(ref advice) = manual_group_advice {
        text.push('\n');
        text.push_str(&advice.text);
        text.push_str("\n\n");
    }

    let supports_outage = supports_dtek_house_outage_notifications(subscription);
    let toggle_label = if subscription.enabled {
        "⏸ Пауза"
    } else if access_issue(subscription) {
        "🔄 Перевірити й відновити"
    } else {
        "▶️ Відновити"
    };
    let schedule_notify_label = if subscription.notify_on_schedule_changes {
        "🔔 Зміни графіка: увімкнено"
    } else {
        "🔕 Зміни графіка: вимкнено"
    };
    let outage_notify_label = if subscription.notify_on_outage_info_changes {
        "🔔 Вимкнення ДТЕК: увімкнено"
    } else {
        "🔕 Вимкнення ДТЕК: вимкнено"
    };
    let delete_old_label = if subscription.delete_old_message_on_schedule_update {
        "🧹 Видаляти старе: так"
    } else {
        "🧹 Видаляти старе: ні"
    };

    if !show_advanced {
        let edit_address = if subscription.line_selection_needs_confirmation {
            "⚡ Вибрати лінію"
        } else {
            "📍 Змінити адресу"
        };
        let mut compact_rows = vec![vec![
            InlineButton::callback(edit_address, format!("manage:edit:{manage_target}")),
            InlineButton::callback(
                "🔢 Змінити групу",
                format!("manage:group_change:{manage_target}"),
            ),
        ]];
        let mut settings_launch: Option<PreparedPostAppearanceLaunch> = None;
        let web_app =
            config.bot.setup_web_app_enabled && !config.bot.setup_web_app_url.trim().is_empty();
        if web_app {
            if config.bot.setup_web_app_authentication_enabled {
                if let Ok(settings_url) = webapp_url_for_settings(
                    &config.bot.setup_web_app_url,
                    &subscription.subscription_id,
                ) {
                    if let Ok(launch) = prepare_post_appearance_launch(
                        state,
                        ports,
                        config,
                        &settings_url,
                        subscription,
                    )
                    .await
                    {
                        compact_rows.push(vec![InlineButton::web_app(
                            "🔔 Сповіщення й вигляд",
                            launch.url.clone(),
                        )]);
                        settings_launch = Some(launch);
                    }
                }
            } else {
                compact_rows.push(vec![InlineButton::callback(
                    "🔔 Сповіщення й вигляд",
                    format!("manage:aw:{manage_target}"),
                )]);
            }
        }
        let form_available = settings_launch.is_some()
            || (web_app && !config.bot.setup_web_app_authentication_enabled);
        compact_rows.push(vec![InlineButton::callback(
            if form_available {
                "⚙️ Інші дії в боті"
            } else {
                "🔔 Сповіщення й вигляд"
            },
            format!("manage:details:{manage_target}"),
        )]);

        if !subscription.enabled && access_issue(subscription) {
            compact_rows.push(vec![InlineButton::callback(
                "🔀 Змінити чат",
                format!("manage:move:{manage_target}"),
            )]);
        } else if subscription.enabled
            && !subscription.line_selection_needs_confirmation
            && !crate::outage_text::is_obsolete_group_error(subscription.last_sync_error.as_deref())
            && issue_for(subscription).is_some()
        {
            compact_rows.push(vec![InlineButton::callback(
                "🔄 Перевірити ще раз",
                format!("manage:sync:{manage_target}"),
            )]);
        }
        if let Some(ref advice) = manual_group_advice {
            compact_rows.extend(advice.buttons.clone());
        }
        let mut delivery = vec![InlineButton::callback(
            toggle_label,
            manage_state_callback(
                subscription,
                "toggle",
                !subscription.enabled,
                normalized_page,
            ),
        )];
        delivery.push(
            match shared_chat_target(&state.borrow(), ports, config, subscription) {
                Some(target) => InlineButton::callback("📣 Додати чат", target),
                None => InlineButton::callback(MAIN_MENU_NEW_BUTTON, "manage:new:0"),
            },
        );
        compact_rows.push(delivery);
        compact_rows.push(vec![
            InlineButton::callback("⬅️ До графіка", format!("manage:schedule:{manage_target}")),
            InlineButton::callback("🏠 Головне меню", "manage:menu:0"),
        ]);

        let delivered = send_or_edit_inline_keyboard_result(
            state,
            ports,
            config,
            chat_id,
            edit_message_id,
            text.trim(),
            &compact_rows,
        )
        .await?;
        if delivered.delivered {
            if let Some(launch) = settings_launch {
                let _ =
                    activate_post_appearance_launch(ports, config, &launch, delivered.message_id)
                        .await;
            }
        }
        return Ok(());
    }

    let mut rows: Vec<Vec<InlineButton>> = vec![
        vec![InlineButton::callback(
            toggle_label,
            manage_state_callback(
                subscription,
                "toggle",
                !subscription.enabled,
                normalized_page,
            ),
        )],
        vec![InlineButton::callback(
            schedule_notify_label,
            manage_state_callback(
                subscription,
                "notify_schedule",
                !subscription.notify_on_schedule_changes,
                normalized_page,
            ),
        )],
        vec![InlineButton::callback(
            delete_old_label,
            manage_state_callback(
                subscription,
                "delete_old_on_update",
                !subscription.delete_old_message_on_schedule_update,
                normalized_page,
            ),
        )],
    ];

    if supports_outage {
        rows.insert(
            2,
            vec![InlineButton::callback(
                outage_notify_label,
                manage_state_callback(
                    subscription,
                    "notify_outage",
                    !subscription.notify_on_outage_info_changes,
                    normalized_page,
                ),
            )],
        );
    }

    if !subscription.enabled && access_issue(subscription) {
        rows.insert(
            1,
            vec![InlineButton::callback(
                "🔀 Змінити чат",
                format!("manage:move:{manage_target}"),
            )],
        );
    }
    add_detailed_notification_settings_rows(&mut rows, subscription, normalized_page);

    if let Some(ref advice) = manual_group_advice {
        rows.extend(advice.buttons.clone());
    }

    let now = Utc::now();
    let tz = config.time_zone();
    let available = |day| {
        try_resolve_manage_schedule_day_preview(subscription, day, tz, now)
            .0
            .is_some()
    };
    let has_today = available("today");
    let has_tomorrow = available("tomorrow");
    if has_today || has_tomorrow {
        let mut sched_row = Vec::new();
        let compact_sel = compact_manage_selector(&subscription.subscription_id);
        if has_today {
            sched_row.push(InlineButton::callback(
                MANAGE_SHOW_TODAY_BUTTON,
                format!("manage:show_day:{compact_sel}|today|{normalized_page}"),
            ));
        }
        if has_tomorrow {
            sched_row.push(InlineButton::callback(
                MANAGE_SHOW_TOMORROW_BUTTON,
                format!("manage:show_day:{compact_sel}|tomorrow|{normalized_page}"),
            ));
        }
        rows.push(sched_row);
    }

    rows.push(vec![
        InlineButton::callback(
            "🎨 Вигляд поста",
            format!("manage:appearance:{manage_target}"),
        ),
        InlineButton::callback(
            "🖼 Оновити фото",
            format!("manage:rephoto_sub:{manage_target}"),
        ),
    ]);

    rows.push(vec![InlineButton::callback(
        "ℹ️ Про графік",
        format!("manage:service:{manage_target}"),
    )]);
    rows.push(vec![InlineButton::callback(
        "🗑 Припинити надсилання",
        format!("manage:delete:{manage_target}"),
    )]);

    rows.push(vec![InlineButton::callback(
        "⬅️ До налаштувань",
        format!("manage:open:{manage_target}"),
    )]);

    let _ = send_or_edit_inline_keyboard(
        state,
        ports,
        config,
        chat_id,
        edit_message_id,
        text.trim(),
        &rows,
    )
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
pub async fn render_manage_service_info(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    subscription: &ChannelSubscriptionState,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
    return_list_page: i32,
) -> BotResult<()> {
    let tz = config.time_zone();
    let now = Utc::now();
    let today = now.with_timezone(&tz).date_naive();
    let history_count = subscription
        .change_history
        .iter()
        .filter(|entry| entry.timestamp_utc.with_timezone(&tz).date_naive() == today)
        .count();

    let normalized_page = return_list_page.max(0);
    let manage_target = build_manage_target_payload(&subscription.subscription_id, normalized_page);

    let mut text = String::from("Сервісна інформація про надсилання\n");
    if let Some(n) = notice.map(str::trim).filter(|v| !v.is_empty()) {
        text.push_str(&sanitize_for_telegram_html(n));
        text.push('\n');
    }
    text.push('\n');
    text.push_str(&format!(
        "Куди надсилати: {}\n",
        sanitize_for_telegram_html(&build_manage_chat_display_name(subscription))
    ));
    text.push_str(&format!(
        "Адреса: {}\n",
        sanitize_for_telegram_html(&subscription.address_label)
    ));
    text.push_str(&format!(
        "ID: {}\n",
        sanitize_for_telegram_html(&subscription.subscription_id)
    ));
    text.push_str(&format!(
        "chat_id: {}\n",
        sanitize_for_telegram_html(&subscription.channel_chat_id)
    ));
    if let Some(topic) = try_build_topic_display_text(subscription) {
        text.push_str(&format!("topic: {}\n", sanitize_for_telegram_html(&topic)));
    }
    text.push_str(&format!(
        "Додано: {}\n",
        format_admin_timestamp(subscription.created_at_utc, tz)
    ));
    text.push_str(&format!(
        "Оновлено: {}\n",
        format_admin_timestamp(subscription.updated_at_utc, tz)
    ));
    text.push_str(&format!("Історія за добу: {history_count}\n\n"));
    text.push_str(&format!(
        "Зміни графіка: {}\n",
        if subscription.notify_on_schedule_changes {
            "увімкнено"
        } else {
            "вимкнено"
        }
    ));
    if supports_dtek_house_outage_notifications(subscription) {
        text.push_str(&format!(
            "Вимкнення ДТЕК за адресою: {}\n",
            if subscription.notify_on_outage_info_changes {
                "увімкнено"
            } else {
                "вимкнено"
            }
        ));
    }
    append_detailed_notification_settings_text(&mut text, subscription);
    text.push_str(&format!(
        "Видаляти попередню версію графіка на ту саму дату: {}",
        if subscription.delete_old_message_on_schedule_update {
            "увімкнено"
        } else {
            "вимкнено"
        }
    ));

    let mut rows = Vec::new();
    if history_count > 0 {
        rows.push(vec![InlineButton::callback(
            "🕓 Історія змін",
            format!("manage:history:{manage_target}"),
        )]);
    }
    rows.push(vec![InlineButton::callback(
        "⬅️ До сповіщень та дій",
        format!("manage:details:{manage_target}"),
    )]);

    let _ = send_or_edit_inline_keyboard(
        state,
        ports,
        config,
        chat_id,
        edit_message_id,
        text.trim(),
        &rows,
    )
    .await?;
    Ok(())
}

pub async fn show_manage_group_pick(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    subscription: &ChannelSubscriptionState,
    edit_message_id: Option<i32>,
    return_list_page: i32,
) -> BotResult<()> {
    let normalized_page = return_list_page.max(0);
    let manage_target = build_manage_target_payload(&subscription.subscription_id, normalized_page);

    if subscription.region_id.trim().is_empty() {
        render_manage_chat_actions(
            state,
            ports,
            config,
            chat_id,
            subscription,
            edit_message_id,
            Some("Для адреси не визначено регіон."),
            normalized_page,
        )
        .await?;
        return Ok(());
    }

    let groups = load_region_group_candidates(ports, config, &subscription.region_id).await;
    if groups.is_empty() {
        render_manage_chat_actions(
            state,
            ports,
            config,
            chat_id,
            subscription,
            edit_message_id,
            Some("Не вдалося отримати список груп для цього регіону."),
            normalized_page,
        )
        .await?;
        return Ok(());
    }

    let active_group = subscription
        .manual_group_key
        .as_deref()
        .or(subscription.group_key.as_deref());
    let mut rows: Vec<Vec<InlineButton>> = Vec::new();
    if has_automatic_group_address(subscription) {
        rows.push(vec![InlineButton::callback(
            "♻️ Автовизначення",
            manage_confirmation_callback(subscription, "group_auto", normalized_page, Utc::now()),
        )]);
    }

    let group_buttons: Vec<InlineButton> = groups
        .iter()
        .map(|g| {
            let is_current = active_group.is_some_and(|a| a.eq_ignore_ascii_case(g));
            let group = format_group_value_for_ui(Some(g), g);
            let label = if is_current {
                format!("✓ {group}")
            } else {
                group
            };
            InlineButton::callback(
                label,
                manage_group_pick_callback(subscription, g, normalized_page),
            )
        })
        .collect();
    let columns = if groups
        .iter()
        .all(|g| format_group_value_for_ui(Some(g), g).chars().count() <= 5)
    {
        4
    } else {
        2
    };
    for chunk in group_buttons.chunks(columns) {
        rows.push(chunk.to_vec());
    }

    rows.push(vec![InlineButton::callback(
        "⬅️ До налаштувань",
        format!("manage:open:{manage_target}"),
    )]);

    let text = format!(
        "🔢 <b>Оберіть групу</b>\n\n💬 {}\n📍 {}",
        sanitize_for_telegram_html(&build_manage_chat_display_name(subscription)),
        sanitize_for_telegram_html(&subscription.address_label)
    );

    let _ =
        send_or_edit_inline_keyboard(state, ports, config, chat_id, edit_message_id, &text, &rows)
            .await?;
    Ok(())
}

pub async fn render_manage_delete_confirm(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    subscription: &ChannelSubscriptionState,
    edit_message_id: Option<i32>,
    return_list_page: i32,
) -> BotResult<()> {
    let normalized_page = return_list_page.max(0);
    let manage_target = build_manage_target_payload(&subscription.subscription_id, normalized_page);
    let topic_line = match try_build_topic_display_text(subscription) {
        Some(topic) => format!("Тема: {}\n", sanitize_for_telegram_html(&topic)),
        None => String::new(),
    };
    let text = format!(
        "Прибрати надсилання в цей чат?\n\nКуди надсилати: {}\nАдреса: {}\n{topic_line}\n\
Графіки за цією адресою більше не надходитимуть сюди. Інші підключення та збережені адреси залишаться.",
        sanitize_for_telegram_html(&build_manage_chat_display_name(subscription)),
        sanitize_for_telegram_html(&subscription.address_label)
    );
    let rows = vec![
        vec![InlineButton::callback(
            "✅ Прибрати надсилання",
            manage_confirmation_callback(subscription, "delete_ok", normalized_page, Utc::now()),
        )],
        vec![InlineButton::callback(
            "⬅️ До сповіщень та дій",
            format!("manage:details:{manage_target}"),
        )],
    ];
    let _ =
        send_or_edit_inline_keyboard(state, ports, config, chat_id, edit_message_id, &text, &rows)
            .await?;
    Ok(())
}

// ── Toggle & Reminder Application ────────────────────────────────────────────

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
async fn apply_manage_setting(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    message_id: Option<i32>,
    callback_id: &str,
    action: &str,
    payload: &str,
) -> BotResult<()> {
    answer_callback_query_safe(ports, config, callback_id, None).await;
    let now = Utc::now();

    // Re-read the callback below after getChat/getChatMember in case settings changed.
    if action == "toggle" {
        let before = try_read_owned_fresh_manage_callback(
            &state.borrow(),
            user_id,
            action,
            payload,
            false,
            now,
        );
        if let Some(sub) = before
            .subscription
            .as_ref()
            .filter(|sub| before.fresh && before.desired && !sub.enabled && access_issue(sub))
        {
            if !super::helpers::can_resume_chat(state, ports, config, &sub.channel_chat_id, user_id)
                .await
            {
                return render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    sub,
                    message_id,
                    Some(super::helpers::RESUME_ACCESS_DENIED),
                    before.page,
                )
                .await;
            }
        }
    }
    let (row, page, desired, fresh, supported) = {
        let mut s = state.borrow_mut();
        let res = try_read_owned_fresh_manage_callback(&s, user_id, action, payload, false, now);
        let supported = res.subscription.as_ref().is_some_and(|sub| {
            !matches!(
                action,
                "notify_outage" | "dtek_emergency_only" | "notify_restoration" | "emergency_sound"
            ) || supports_dtek_house_outage_notifications(sub)
        });
        let updated = if res.fresh && supported {
            if let Some(sub_id) = res.subscription.as_ref().map(|r| r.subscription_id.clone()) {
                if let Some(sub) = s.persistent.subscriptions.get_mut(&sub_id) {
                    let current = match action {
                        "toggle" => sub.enabled,
                        "notify_schedule" => sub.notify_on_schedule_changes,
                        "notify_outage" => sub.notify_on_outage_info_changes,
                        "dtek_emergency_only" => sub.dtek_outage_emergency_only,
                        "notify_restoration" => sub.notify_on_restoration_time_changes,
                        "emergency_sound" => sub
                            .post_appearance_settings
                            .as_ref()
                            .is_none_or(|s| s.emergency_sound_enabled),
                        _ => sub.delete_old_message_on_schedule_update,
                    };
                    if current != res.desired {
                        match action {
                            "toggle" => sub.enabled = res.desired,
                            "notify_schedule" => sub.notify_on_schedule_changes = res.desired,
                            "notify_outage" => sub.notify_on_outage_info_changes = res.desired,
                            "dtek_emergency_only" => sub.dtek_outage_emergency_only = res.desired,
                            "emergency_sound" => {
                                sub.post_appearance_settings
                                    .get_or_insert_with(Default::default)
                                    .emergency_sound_enabled = res.desired;
                            }
                            "notify_restoration" => {
                                sub.notify_on_restoration_time_changes = res.desired
                            }
                            _ => sub.delete_old_message_on_schedule_update = res.desired,
                        }
                        sub.updated_at_utc = now;
                        let cloned = sub.clone();
                        s.state_dirty = true;
                        s.publish_snapshot();
                        Some(cloned)
                    } else {
                        Some(sub.clone())
                    }
                } else {
                    res.subscription
                }
            } else {
                res.subscription
            }
        } else {
            res.subscription
        };
        (updated, res.page, res.desired, res.fresh, supported)
    };

    if !fresh {
        refresh_stale_manage_callback(
            state,
            ports,
            config,
            chat_id,
            user_id,
            message_id,
            row.as_ref(),
            page,
        )
        .await?;
        return Ok(());
    }

    let Some(sub) = row else {
        return Ok(());
    };

    if !supported {
        render_manage_chat_actions(
            state,
            ports,
            config,
            chat_id,
            &sub,
            message_id,
            Some("Сповіщення ДТЕК про вимкнення доступні для конкретної адреси в регіонах ДТЕК. Налаштування не змінено."),
            page,
        )
        .await?;
        return Ok(());
    }

    let mut resume_notice = None;
    if action == "toggle" && desired && access_issue(&sub) {
        resume_notice = Some(
            queue_interactive_sync(
                state,
                ports,
                config,
                chat_id,
                user_id,
                Some(&sub.subscription_id),
                false,
                "manual",
            )
            .await,
        );
    }
    let notice = match (action, desired) {
        ("toggle", true) => resume_notice.as_deref().unwrap_or("Надсилання в цей чат увімкнено."),
        ("toggle", false) => "Надсилання в цей чат призупинено.",
        ("notify_schedule", true) => "Сповіщення про зміни графіка в цьому чаті увімкнено.",
        ("notify_schedule", false) => "Сповіщення про зміни графіка в цьому чаті вимкнено.",
        ("notify_outage", true) => "Сповіщення ДТЕК про вимкнення за адресою в цьому чаті увімкнено.",
        ("notify_outage", false) => "Сповіщення ДТЕК про вимкнення за адресою в цьому чаті вимкнено.",
        ("dtek_emergency_only", true) => {
            "У цьому чаті повідомлятимемо лише про аварійні вимкнення ДТЕК, без стабілізаційних і планових."
        }
        ("dtek_emergency_only", false) => {
            "У цьому чаті повідомлятимемо про всі вимкнення ДТЕК: аварійні, стабілізаційні та планові."
        }
        ("emergency_sound", true) => "Аварійні повідомлення матимуть звук поза тихими годинами, якщо це дозволено в Telegram.",
        ("emergency_sound", false) => "Аварійні повідомлення завжди надходитимуть без звуку.",
        ("notify_restoration", true) => {
            "Сповіщення про зміну орієнтовного часу відновлення увімкнено."
        }
        ("notify_restoration", false) => {
            "Сповіщення про зміну орієнтовного часу відновлення вимкнено."
        }
        (_, true) => "Старі повідомлення видалятимуться після оновлення графіка.",
        (_, false) => "Старі повідомлення зберігатимуться після оновлення графіка.",
    };

    render_manage_chat_actions(
        state,
        ports,
        config,
        chat_id,
        &sub,
        message_id,
        Some(notice),
        page,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
async fn apply_manage_reminder(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    message_id: Option<i32>,
    callback_id: &str,
    payload: &str,
) -> BotResult<()> {
    answer_callback_query_safe(ports, config, callback_id, None).await;
    let now = Utc::now();

    let (row, page, minutes, fresh, supported) = {
        let mut s = state.borrow_mut();
        let parts: Vec<&str> = payload.split('|').collect();
        let owned = parts
            .first()
            .and_then(|sel| find_owned_subscription_by_selector(&s, user_id, sel));
        let mut page = 0i32;
        let mut minutes = 0i32;
        let mut fresh = false;
        let supported = owned.as_ref().is_some_and(supports_schedule_reminders);

        if let Some(ref sub) = owned {
            if let [_, page_raw, mins_raw, fp] = parts.as_slice() {
                if let (Ok(p), Ok(m)) = (page_raw.parse::<i32>(), mins_raw.parse::<i32>()) {
                    if p >= 0 && matches!(m, 0 | 15 | 30) {
                        page = p;
                        minutes = m;
                        let expected = manage_config_fingerprint_for_sub(
                            sub,
                            &format!("reminder_minutes:{mins_raw}"),
                        );
                        fresh = *fp == expected;
                    }
                }
            }
        }

        let updated = if fresh && supported {
            if let Some(sub_id) = owned.as_ref().map(|r| r.subscription_id.clone()) {
                if let Some(sub) = s.persistent.subscriptions.get_mut(&sub_id) {
                    if sub.reminder_minutes != minutes {
                        sub.set_reminder_minutes(minutes);
                        sub.reminder_configured_at_utc = Some(now);
                        sub.updated_at_utc = now;
                        let cloned = sub.clone();
                        s.state_dirty = true;
                        s.publish_snapshot();
                        Some(cloned)
                    } else {
                        Some(sub.clone())
                    }
                } else {
                    owned
                }
            } else {
                owned
            }
        } else {
            owned
        };

        (updated, page, minutes, fresh, supported)
    };

    if !fresh {
        refresh_stale_manage_callback(
            state,
            ports,
            config,
            chat_id,
            user_id,
            message_id,
            row.as_ref(),
            page.max(0),
        )
        .await?;
        return Ok(());
    }

    let Some(sub) = row else {
        return Ok(());
    };

    if !supported {
        render_manage_chat_actions(
            state,
            ports,
            config,
            chat_id,
            &sub,
            message_id,
            Some("Нагадування доступні для окремої адреси або групи в регіонах ДТЕК. Налаштування не змінено."),
            page,
        )
        .await?;
        return Ok(());
    }

    let notice = if minutes == 0 {
        "Нагадування перед вимкненням у цьому чаті вимкнено.".to_string()
    } else {
        format!(
            "Нагадаємо в цьому чаті за {minutes} хвилин перед вимкненням за актуальним графіком."
        )
    };

    render_manage_chat_actions(
        state,
        ports,
        config,
        chat_id,
        &sub,
        message_id,
        Some(&notice),
        page,
    )
    .await
}

// ── Top-Level `manage:*` Callback Dispatcher (`HostedService.cs:533-1470`) ───

#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# FSM manage handler signature"
)]
pub async fn handle_manage_callback(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    callback_message_id: i32,
    callback_id: &str,
    action: &str,
    payload: &str,
) -> BotResult<()> {
    if user_id <= 0 || chat_id != user_id {
        answer_callback_query_safe(
            ports,
            config,
            callback_id,
            Some("Відкрийте меню в особистому чаті з ботом."),
        )
        .await;
        return Ok(());
    }
    let message_id = (callback_message_id > 0).then_some(callback_message_id);

    match action {
        "issues" | "schedules" | "schedule" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            super::schedule_view::render_overview(
                state, ports, config, user_id, message_id, action, payload,
            )
            .await?;
            return Ok(());
        }
        "new" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            super::navigation::navigate_to_add(state, ports, config, chat_id, user_id, message_id)
                .await?;
            return Ok(());
        }
        "help" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            return super::commands::show_help_screen(
                state, ports, config, chat_id, user_id, message_id,
            )
            .await;
        }
        "settings" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let _ =
                navigate_to_settings(state, ports, config, chat_id, user_id, message_id).await?;
            return Ok(());
        }
        "advanced" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let enable = payload != "off";
            let was_advanced = {
                let mut s = state.borrow_mut();
                let prev = s.is_advanced_menu_enabled(user_id);
                s.set_advanced_menu_enabled(user_id, enable);
                prev
            };
            let msg = if enable {
                "Додаткові можливості відкрито. Повернутися можна кнопкою «Просте меню»."
            } else {
                "Додаткові можливості приховано."
            };
            if !return_to_main_menu(
                state,
                ports,
                config,
                chat_id,
                user_id,
                callback_message_id,
                msg,
            )
            .await?
            {
                state
                    .borrow_mut()
                    .set_advanced_menu_enabled(user_id, was_advanced);
            }
            return Ok(());
        }
        "known_group" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            return super::setup_wizard::start_known_group_setup(state, ports, config, user_id)
                .await;
        }
        "move" => {
            let target = try_parse_manage_target_payload(payload).and_then(|(selector, page)| {
                find_owned_subscription_by_selector(&state.borrow(), user_id, &selector)
                    .filter(|sub| !sub.enabled && access_issue(sub))
                    .map(|sub| (sub, page))
            });
            let Some((sub, page)) = target else {
                answer_callback_query_safe(
                    ports,
                    config,
                    callback_id,
                    Some("Підключення змінилося. Відкрийте список ще раз."),
                )
                .await;
                return Ok(());
            };
            answer_callback_query_safe(ports, config, callback_id, None).await;
            return super::setup_wizard::start_chat_move(
                state, ports, config, &sub, message_id, page,
            )
            .await;
        }
        "add" => {
            answer_callback_query_safe(ports, config, callback_id, Some("Відкриваю додавання..."))
                .await;
            start_setup(state, ports, config, chat_id, user_id, None, message_id, 0).await?;
            return Ok(());
        }
        "menu" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let _ = return_to_main_menu(
                state,
                ports,
                config,
                chat_id,
                user_id,
                callback_message_id,
                "Головне меню.",
            )
            .await?;
            return Ok(());
        }
        "list" => {
            let page = payload.trim().parse::<i32>().unwrap_or(0).max(0);
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let _ = navigate_to_manage_list(
                state, ports, config, chat_id, user_id, page, message_id, None,
            )
            .await?;
            return Ok(());
        }
        "open" | "details" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = {
                let mut s = state.borrow_mut();
                let found = find_owned_subscription_by_selector(&s, user_id, &selector);
                if let Some(ref f) = found {
                    if action == "details" {
                        s.expanded_manage_settings
                            .insert(user_id, f.subscription_id.clone());
                    } else {
                        s.expanded_manage_settings.remove(&user_id);
                    }
                }
                found
            };
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            render_manage_chat_actions_core(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                None,
                return_page,
                action == "details",
            )
            .await?;
            return Ok(());
        }
        "service" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            render_manage_service_info(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                None,
                return_page,
            )
            .await?;
            return Ok(());
        }
        "toggle"
        | "notify_schedule"
        | "notify_outage"
        | "dtek_emergency_only"
        | "notify_restoration"
        | "emergency_sound"
        | "delete_old_on_update" => {
            apply_manage_setting(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                action,
                payload,
            )
            .await?;
            return Ok(());
        }
        "reminder_minutes" => {
            apply_manage_reminder(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                payload,
            )
            .await?;
            return Ok(());
        }
        "sync" => {
            answer_callback_query_safe(ports, config, callback_id, Some("Синхронізую...")).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            if !subscription.enabled {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    &subscription,
                    message_id,
                    Some("Адресу вимкнено. Увімкніть її перед синхронізацією."),
                    return_page,
                )
                .await?;
                return Ok(());
            }
            let notice = queue_interactive_sync(
                state,
                ports,
                config,
                chat_id,
                user_id,
                Some(&subscription.subscription_id),
                false,
                "manual",
            )
            .await;
            let refreshed = find_owned_subscription_by_selector(
                &state.borrow(),
                user_id,
                &subscription.subscription_id,
            );
            if let Some(ref sub_ref) = refreshed {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    sub_ref,
                    message_id,
                    Some(&notice),
                    return_page,
                )
                .await?;
            } else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення вже видалено або воно недоступне."),
                )
                .await?;
            }
            return Ok(());
        }
        "show_day" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, day_selector, return_page)) =
                try_parse_manage_show_day_payload(payload)
            else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Не вдалося визначити день розкладу."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let tz = config.time_zone();
            let (day_opt, day_label) = try_resolve_manage_schedule_day_preview(
                &subscription,
                &day_selector,
                tz,
                Utc::now(),
            );
            let Some(day_state) = day_opt else {
                show_schedule_notice(
                    state,
                    ports,
                    config,
                    chat_id,
                    message_id,
                    &build_manage_target_payload(&subscription.subscription_id, return_page),
                    &format!("Розклад на {day_label} зараз недоступний."),
                )
                .await?;
                return Ok(());
            };
            if day_state.message_id <= 0 {
                show_schedule_notice(
                    state,
                    ports,
                    config,
                    chat_id,
                    message_id,
                    &build_manage_target_payload(&subscription.subscription_id, return_page),
                    &format!("Розклад на {day_label} ще не опубліковано."),
                )
                .await?;
                return Ok(());
            }

            let mut preview_rows = Vec::new();
            let mut preview_text = format!(
                "📅 Розклад на {day_label} ({})\n🏠 {}\n🔌 {}\n{}",
                format_epoch_dd_mm_yyyy(day_state.day_epoch, tz),
                sanitize_for_telegram_html(super::schedule_view::overview_address(&subscription)),
                sanitize_for_telegram_html(&resolve_subscription_group_text_for_ui(
                    &subscription,
                    "невідома"
                )),
                sanitize_for_telegram_html(&day_state.schedule_slots_summary),
            );
            if let Some(callback) =
                day_send_callback(&subscription, &day_state, return_page, tz, Utc::now())
            {
                let target = build_manage_chat_display_name(&subscription);
                let topic = try_build_topic_display_text(&subscription)
                    .map(|name| format!(" · {name}"))
                    .unwrap_or_default();
                preview_text = format!(
                    "Попередній перегляд для чату «{}»\n\n{}",
                    sanitize_for_telegram_html(&format!("{target}{topic}")),
                    day_send_text(&subscription, &day_state, tz),
                );
                preview_rows.push(vec![InlineButton::callback(
                    MANAGE_SEND_TO_CHANNEL_BUTTON,
                    callback,
                )]);
            } else if let Some(issue) = issue_for(&subscription) {
                preview_text.push_str(&format!("\n\n⚠️ Останній збережений графік. {issue}"));
            }
            preview_rows.push(vec![InlineButton::callback(
                "⬅️ До графіка",
                format!(
                    "manage:schedule:{}",
                    build_manage_target_payload(&subscription.subscription_id, return_page)
                ),
            )]);
            let res = ports
                .telegram
                .send_inline_keyboard(
                    &config.bot.bot_token,
                    chat_id,
                    &preview_text,
                    &preview_rows,
                    SendLane::Interactive,
                )
                .await?;
            if !res.success {
                show_schedule_notice(
                    state,
                    ports,
                    config,
                    chat_id,
                    message_id,
                    &build_manage_target_payload(&subscription.subscription_id, return_page),
                    "Не вдалося надіслати попередній перегляд. Спробуйте ще раз.",
                )
                .await?;
            }
            // The preview is a separate message. Keep the initiating schedule or details intact.
            return Ok(());
        }
        "send_day" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, day_key, return_page, _)) =
                try_parse_manage_send_day_payload(payload)
            else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Попередній перегляд застарів. Відкрийте актуальний графік ще раз."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let tz = config.time_zone();
            let now = Utc::now();
            let day = subscription.day_messages.get(day_key).filter(|day| {
                callback_message_id > 0
                    && chat_id == user_id
                    && day.day_epoch.to_string() == day_key
                    && day_send_callback(&subscription, day, return_page, tz, now).is_some_and(
                        |expected| expected.strip_prefix("manage:send_day:") == Some(payload),
                    )
            });
            let Some(day) = day else {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    &subscription,
                    message_id,
                    Some(
                        "Перегляд застарів або надсилання призупинено. Оберіть актуальний графік.",
                    ),
                    return_page,
                )
                .await?;
                return Ok(());
            };
            let current = state.borrow().publication_reader();
            let can_send = || {
                current(&subscription.subscription_id).is_some_and(|live| {
                    live.owner_user_id == user_id
                        && live.day_messages.get(day_key).is_some_and(|d| {
                            d.day_epoch.to_string() == day_key
                                && day_send_callback(&live, d, return_page, tz, Utc::now())
                                    .is_some_and(|expected| {
                                        expected.strip_prefix("manage:send_day:") == Some(payload)
                                    })
                        })
                })
            };
            if !super::helpers::can_resume_chat(
                state,
                ports,
                config,
                &subscription.channel_chat_id,
                user_id,
            )
            .await
            {
                return render_manage_chat_actions(
                    state, ports, config, chat_id, &subscription, message_id,
                    Some("Не вдалося підтвердити права на публікацію. Перевірте свої права адміністратора й дозвіл бота надсилати повідомлення."),
                    return_page,
                ).await;
            }
            let body = day_send_text(&subscription, day, tz);
            let send_res = ports
                .telegram
                .send_publication_text(
                    &config.bot.bot_token,
                    SendTextRequest {
                        chat_id: subscription.channel_chat_id.clone(),
                        text: body,
                        lane: SendLane::Interactive,
                        remove_reply_keyboard: false,
                        reply_to_message_id: None,
                        message_thread_id: subscription.message_thread_id,
                        disable_notification: false,
                    },
                    &can_send,
                )
                .await?;

            if !send_res.success {
                let reason = match send_res.error_text.as_deref() {
                    Some("publication_superseded") => {
                        "Графік або налаштування змінилися. Перегляньте актуальний графік."
                            .to_owned()
                    }
                    Some(err) => format!("Не вдалося надіслати графік у чат. {err}"),
                    None => "Telegram не підтвердив надсилання. Спочатку перевірте чат.".to_owned(),
                };
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    &subscription,
                    None,
                    Some(&reason),
                    return_page,
                )
                .await?;
                return Ok(());
            }

            if let Some(mid) = send_res.message_id.filter(|&id| id > 0 && can_send()) {
                let mut s = state.borrow_mut();
                if let Some(live) = s
                    .persistent
                    .subscriptions
                    .get_mut(&subscription.subscription_id)
                {
                    if let Some(dm) = live.day_messages.get_mut(day_key).filter(|dm| {
                        dm.message_id == day.message_id && dm.content_hash == day.content_hash
                    }) {
                        dm.manual_reply_message_id = Some(mid);
                        s.state_dirty = true;
                        s.publish_snapshot();
                    }
                }
            }

            show_schedule_notice(
                state,
                ports,
                config,
                chat_id,
                None,
                &build_manage_target_payload(&subscription.subscription_id, return_page),
                "Графік надіслано в чат.",
            )
            .await?;
            retire_inline_controls(ports, config, chat_id, callback_message_id).await;
            return Ok(());
        }
        "edit" => {
            answer_callback_query_safe(
                ports,
                config,
                callback_id,
                Some("Відкриваю редагування..."),
            )
            .await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            start_setup(
                state,
                ports,
                config,
                chat_id,
                user_id,
                Some(&subscription.subscription_id),
                message_id,
                return_page,
            )
            .await?;
            return Ok(());
        }
        "group_help" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let hint = format!(
                "Щоб задати ручну групу: /setgroup {} 3.2",
                subscription.subscription_id
            );
            render_manage_chat_actions(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                Some(&hint),
                return_page,
            )
            .await?;
            return Ok(());
        }
        "group_change" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            show_manage_group_pick(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                return_page,
            )
            .await?;
            return Ok(());
        }
        "group_pick" => {
            answer_callback_query_safe(ports, config, callback_id, Some("Оновлюю групу...")).await;
            let pick = try_read_fresh_group_pick(&state.borrow(), user_id, payload);
            if !pick.fresh {
                refresh_stale_manage_callback(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    message_id,
                    pick.subscription.as_ref(),
                    pick.page,
                )
                .await?;
                return Ok(());
            }
            let Some(sub) = pick.subscription else {
                return Ok(());
            };
            let sub_id = sub.subscription_id.clone();
            {
                let mut s = state.borrow_mut();
                if let Some(live) = s.persistent.subscriptions.get_mut(&sub_id) {
                    leave_all_groups_mode(config, live, Some(&pick.group));
                    live.manual_group_key = Some(pick.group.clone());
                    live.group_key = Some(pick.group.clone());
                    live.group_label = Some(build_manual_group_label(&pick.group));
                    if !has_automatic_group_address(live) {
                        live.address_label = crate::outage_text::build_group_only_address_label(
                            Some(&config.region_display_name(&live.region_id)),
                            &pick.group,
                        );
                    }
                    remember_owner_notified_sync_error(live);
                    if !super::schedule_view::access_issue(live) {
                        live.last_sync_error = None;
                    }
                    live.updated_at_utc = Utc::now();
                    s.state_dirty = true;
                    s.publish_snapshot();
                }
            }
            let notice = queue_interactive_sync(
                state,
                ports,
                config,
                chat_id,
                user_id,
                Some(&sub_id),
                false,
                "manual",
            )
            .await;
            let refreshed = find_owned_subscription_by_selector(&state.borrow(), user_id, &sub_id);
            if let Some(ref sub_ref) = refreshed {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    sub_ref,
                    message_id,
                    Some(&notice),
                    pick.page,
                )
                .await?;
            } else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    pick.page,
                    message_id,
                    Some("Підключення вже видалено або воно недоступне."),
                )
                .await?;
            }
            return Ok(());
        }
        "group_auto" => {
            answer_callback_query_safe(ports, config, callback_id, Some("Оновлюю...")).await;
            let res = try_read_owned_fresh_manage_callback(
                &state.borrow(),
                user_id,
                action,
                payload,
                true,
                Utc::now(),
            );
            if !res.fresh {
                refresh_stale_manage_callback(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    message_id,
                    res.subscription.as_ref(),
                    res.page,
                )
                .await?;
                return Ok(());
            }
            let Some(sub) = res.subscription else {
                return Ok(());
            };
            if !has_automatic_group_address(&sub) {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    &sub,
                    message_id,
                    Some("Для автовизначення потрібна адреса будинку. Ваша вибрана група залишається без змін."),
                    res.page,
                )
                .await?;
                return Ok(());
            }
            if sub
                .manual_group_key
                .as_deref()
                .is_none_or(|g| g.trim().is_empty())
            {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    &sub,
                    message_id,
                    Some("Ручну групу не встановлено."),
                    res.page,
                )
                .await?;
                return Ok(());
            }
            let notice = enable_automatic_group(
                state,
                ports,
                config,
                &sub.subscription_id,
                res.bound_group.as_deref(),
            )
            .await;
            let refreshed =
                find_owned_subscription_by_selector(&state.borrow(), user_id, &sub.subscription_id);
            if let Some(ref sub_ref) = refreshed {
                render_manage_chat_actions(
                    state,
                    ports,
                    config,
                    chat_id,
                    sub_ref,
                    message_id,
                    Some(&notice),
                    res.page,
                )
                .await?;
            } else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    res.page,
                    message_id,
                    Some("Підключення вже видалено або воно недоступне."),
                )
                .await?;
            }
            return Ok(());
        }
        "history" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let tz = config.time_zone();
            let now = Utc::now();
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(mut subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };

            // History is a view. Filter the owned copy without pruning persisted records.
            prune_daily_change_history(&mut subscription, tz, now);
            let history_text = build_daily_history_text(&subscription, tz, now);
            let file_name = build_history_txt_file_name(&subscription, tz, now);
            let date_label = now.with_timezone(&tz).format("%d.%m.%Y").to_string();
            let doc_res = ports
                .telegram
                .send_document(
                    &config.bot.bot_token,
                    chat_id,
                    history_text.into_bytes(),
                    &file_name,
                    &format!("Історія змін за {date_label}"),
                    SendLane::Interactive,
                )
                .await?;

            let notice = if doc_res.success {
                "Історію змін надіслано одним .txt файлом.".to_string()
            } else {
                let pages = build_daily_history_messages(&subscription, tz, now);
                for page_msg in &pages {
                    let _ = send_private_text_safe(state, ports, config, chat_id, page_msg, false)
                        .await?;
                }
                let err = truncate_text_for_message(
                    doc_res.error_text.as_deref().unwrap_or("невідома помилка"),
                    120,
                );
                if pages.len() > 1 {
                    format!(
                        "Файл не надіслався ({err}), тому історію надіслано повідомленнями ({} стор.).",
                        pages.len()
                    )
                } else {
                    format!(
                        "Файл не надіслався ({err}), тому історію надіслано окремим повідомленням."
                    )
                }
            };

            show_schedule_notice(
                state,
                ports,
                config,
                chat_id,
                message_id,
                &build_manage_target_payload(&subscription.subscription_id, return_page),
                &notice,
            )
            .await?;
            return Ok(());
        }
        "delete" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            render_manage_delete_confirm(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                return_page,
            )
            .await?;
            return Ok(());
        }
        "delete_ok" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let res = try_read_owned_fresh_manage_callback(
                &state.borrow(),
                user_id,
                action,
                payload,
                true,
                Utc::now(),
            );
            if !res.fresh {
                refresh_stale_manage_callback(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    message_id,
                    res.subscription.as_ref(),
                    res.page,
                )
                .await?;
                return Ok(());
            }
            let notice = if let Some(sub) = res.subscription {
                {
                    let mut s = state.borrow_mut();
                    let sub_id = &sub.subscription_id;
                    s.persistent.subscriptions.remove(sub_id);
                    let routing_changed = s.data_api_saved_bindings.remove(sub_id).is_some()
                        | s.data_api_binding_cutovers.remove(sub_id).is_some()
                        | s.data_api_regional_activations.remove(sub_id).is_some();
                    s.expanded_manage_settings
                        .retain(|_, expanded_id| expanded_id != sub_id);
                    s.recent_template_editor_grants.remove(sub_id);
                    s.missing_chat_notice_retry_at.remove(sub_id);
                    s.reconcile_source_sync_regions();
                    s.state_dirty = true;
                    s.publish_snapshot();
                    if routing_changed {
                        s.publish_routing_snapshot();
                    }
                }
                if data_api_enabled(ports, config) {
                    "Надсилання припинено. Збережені адреси й попередні повідомлення залишилися."
                } else {
                    "Підключення прибрано. Раніше надіслані повідомлення залишено."
                }
            } else {
                "Підключення не знайдено або доступ втрачено."
            };
            let _ = render_legacy_manage_list(
                state,
                ports,
                config,
                chat_id,
                user_id,
                res.page,
                message_id,
                Some(notice),
            )
            .await?;
            return Ok(());
        }
        "appearance" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            render_manage_post_appearance(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                None,
                return_page,
            )
            .await?;
            return Ok(());
        }
        "appearance_toggle" => {
            apply_manage_appearance_toggle(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                payload,
            )
            .await?;
            return Ok(());
        }
        "appearance_preset" => {
            apply_manage_appearance_preset(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                payload,
            )
            .await?;
            return Ok(());
        }
        "appearance_webapp" => {
            send_manage_appearance_legacy_webapp(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                payload,
            )
            .await?;
            return Ok(());
        }
        "rephoto_sub" => {
            answer_callback_query_safe(ports, config, callback_id, Some("Оновлюю зображення..."))
                .await;
            let Some((selector, return_page)) = try_parse_manage_target_payload(payload) else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    0,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let sub = find_owned_subscription_by_selector(&state.borrow(), user_id, &selector);
            let Some(subscription) = sub else {
                let _ = render_legacy_manage_list(
                    state,
                    ports,
                    config,
                    chat_id,
                    user_id,
                    return_page,
                    message_id,
                    Some("Підключення не знайдено або доступ втрачено."),
                )
                .await?;
                return Ok(());
            };
            let notice = queue_interactive_sync(
                state,
                ports,
                config,
                chat_id,
                user_id,
                Some(&subscription.subscription_id),
                false,
                TEMPLATE_EDITOR_SYNC_KIND,
            )
            .await;
            render_manage_chat_actions(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                Some(&notice),
                return_page,
            )
            .await?;
            return Ok(());
        }
        "noop" => {
            answer_callback_query_safe(ports, config, callback_id, None).await;
            return Ok(());
        }
        _ => {}
    }

    answer_callback_query_safe(ports, config, callback_id, Some("Невідома кнопка.")).await;
    Ok(())
}
