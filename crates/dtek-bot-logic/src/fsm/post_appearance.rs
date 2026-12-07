//! Post appearance settings validation, presets, toggle callbacks, quiet-hours comparison,
//! sample caption preview, and WebApp launch lifecycle.
//!
//! Ported from `PostAppearance.cs`, `WebAppPreferences.cs`, `WebAppSubmissions.cs`,
//! and `HostedService.cs` (`TryParsePostAppearanceWebAppData`, `HandlePostAppearanceWebAppDataAsync`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use chrono::Utc;
use serde_json::Value;

use dtek_core::auth::{TelegramWebAppLaunchIdentity, TelegramWebAppLaunchToken};
use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{ChannelSubscriptionState, PostAppearanceSettings};

use crate::error::{BotLogicError, BotResult};
use crate::fsm::helpers::{
    answer_callback_query_safe, build_manage_chat_display_name,
    find_owned_subscription_by_selector, image_template_label, manage_config_fingerprint_for_sub,
    normalize_image_template_id, post_appearance_look_equal, retire_inline_controls,
    save_state_snapshot, send_or_edit_inline_keyboard, send_or_edit_inline_keyboard_result,
    send_private_text_safe, truncate_text_for_message, try_read_json_str, webapp_url_build,
    webapp_url_for_settings, webapp_url_with_fragment_value,
};
use crate::fsm::manage::{refresh_stale_manage_callback, render_legacy_manage_list};
use crate::fsm::template_editor::{
    build_template_editor_url, issue_template_editor_grant, queue_template_refresh,
};
use crate::parsing::{
    build_manage_target_payload, compact_manage_selector, sanitize_for_telegram_html,
    try_parse_manage_target_payload,
};
use crate::ports::{BotPorts, BotRuntimeConfig, DayRendererPort, InlineButton, SendLane};
use crate::state::BotRuntimeState;

const MAX_CUSTOM_HTML_BYTES: usize = 256 * 1024;

/// Parsed WebApp post-appearance update carrying explicit field presence flags so older
/// Mini App versions preserve fields they did not submit (`WebAppPreferences.cs:14-44`).
#[derive(Debug, Clone)]
pub struct PostAppearanceWebAppUpdate {
    pub settings: PostAppearanceSettings,
    pub includes_image_template_id: bool,
    pub includes_custom_image_template_html: bool,
    pub includes_show_schedule_changes: bool,
    pub includes_quiet_hours: bool,
}

impl PostAppearanceWebAppUpdate {
    /// Parses a camelCase or PascalCase JSON object, rejecting duplicate keys case-insensitively.
    #[must_use]
    pub fn from_json_value(element: &Value) -> Option<Self> {
        let obj = element.as_object()?;
        let mut fields = HashSet::new();
        let mut normalized_map = serde_json::Map::new();
        for (k, v) in obj {
            let lower = k.to_ascii_lowercase();
            if !fields.insert(lower.clone()) {
                return None;
            }
            if let Some(pascal) = map_appearance_field_to_pascal(&lower) {
                normalized_map.insert(pascal.to_string(), v.clone());
            }
        }
        let settings: PostAppearanceSettings =
            serde_json::from_value(Value::Object(normalized_map)).ok()?;
        Some(Self {
            settings,
            includes_image_template_id: fields.contains("imagetemplateid"),
            includes_custom_image_template_html: fields.contains("customimagetemplatehtml"),
            includes_show_schedule_changes: fields.contains("showschedulechanges"),
            includes_quiet_hours: fields.contains("quiethoursenabled"),
        })
    }

    /// Inherits image-template, change-highlight, and quiet-hours fields omitted by older forms.
    pub fn inherit_omitted_image_template_fields(
        &mut self,
        current: Option<&PostAppearanceSettings>,
    ) {
        if !self.includes_image_template_id {
            self.settings.image_template_id = current
                .map(|c| c.image_template_id.clone())
                .unwrap_or_else(|| "standard".to_string());
        }
        if !self.includes_custom_image_template_html {
            self.settings.custom_image_template_html =
                current.and_then(|c| c.custom_image_template_html.clone());
        }
        if !self.includes_show_schedule_changes {
            self.settings.show_schedule_changes = current.is_some_and(|c| c.show_schedule_changes);
        }
        if !self.includes_quiet_hours {
            self.settings.quiet_hours_enabled = current.is_some_and(|c| c.quiet_hours_enabled);
            self.settings.quiet_hours_start = current.map(|c| c.quiet_hours_start).unwrap_or(22);
            self.settings.quiet_hours_end = current.map(|c| c.quiet_hours_end).unwrap_or(7);
        }
    }
}

fn map_appearance_field_to_pascal(lower: &str) -> Option<&'static str> {
    match lower {
        "imagetemplateid" => Some("ImageTemplateId"),
        "customimagetemplatehtml" => Some("CustomImageTemplateHtml"),
        "showschedulechanges" => Some("ShowScheduleChanges"),
        "quiethoursenabled" => Some("QuietHoursEnabled"),
        "quiethoursstart" => Some("QuietHoursStart"),
        "quiethoursend" => Some("QuietHoursEnd"),
        "showdateline" => Some("ShowDateLine"),
        "showaddressline" => Some("ShowAddressLine"),
        "showgroupline" => Some("ShowGroupLine"),
        "showoutagetimeslines" => Some("ShowOutageTimesLines"),
        "showoutageinfoline" => Some("ShowOutageInfoLine"),
        "showupdatetimeline" => Some("ShowUpdateTimeLine"),
        "showweekday" => Some("ShowWeekday"),
        "showoutageduration" => Some("ShowOutageDuration"),
        "showtotaloutagehours" => Some("ShowTotalOutageHours"),
        "multilineintervals" => Some("MultilineIntervals"),
        "blanklinebetweensections" => Some("BlankLineBetweenSections"),
        "dateprefix" => Some("DatePrefix"),
        "addressprefix" => Some("AddressPrefix"),
        "groupprefix" => Some("GroupPrefix"),
        "outageprefix" => Some("OutagePrefix"),
        "possibleprefix" => Some("PossiblePrefix"),
        "infoprefix" => Some("InfoPrefix"),
        "updatetimeprefix" => Some("UpdateTimePrefix"),
        "nooutageprefix" => Some("NoOutagePrefix"),
        "nodataprefix" => Some("NoDataPrefix"),
        "totaloutageprefix" => Some("TotalOutagePrefix"),
        "customaddresstext" => Some("CustomAddressText"),
        "headertext" => Some("HeaderText"),
        "footertext" => Some("FooterText"),
        _ => None,
    }
}

/// Prepared signed post-appearance WebApp launch capability.
#[derive(Debug, Clone)]
pub struct PreparedPostAppearanceLaunch {
    pub url: String,
    pub fingerprint: String,
    pub identity: TelegramWebAppLaunchIdentity,
    pub editor_grant: Option<String>,
}

/// Returns `true` when post look changed, ignoring quiet-hours sound settings.
#[must_use]
pub fn has_post_appearance_changed(
    previous: Option<&PostAppearanceSettings>,
    current: Option<&PostAppearanceSettings>,
) -> bool {
    !post_appearance_look_equal(previous, current)
}

/// Validates and normalizes `PostAppearanceSettings` in place (`PostAppearance.cs:28-53`).
pub fn normalize_post_appearance_settings(
    settings: &mut PostAppearanceSettings,
    renderer: &dyn DayRendererPort,
) -> Result<(), String> {
    settings.image_template_id = normalize_image_template_id(Some(&settings.image_template_id));
    settings.custom_image_template_html = match settings.custom_image_template_html.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            if raw.len() > MAX_CUSTOM_HTML_BYTES {
                return Err("Завантажте HTML-шаблон розміром до 256 КіБ.".to_string());
            }
            Some(renderer.validate_custom_html(raw)?)
        }
        _ => None,
    };

    if settings.image_template_id == "custom" && settings.custom_image_template_html.is_none() {
        return Err(
            "Завантажте HTML-шаблон розміром до 256 КіБ або оберіть готовий вигляд.".to_string(),
        );
    }

    if !(0..=23).contains(&settings.quiet_hours_start)
        || !(0..=23).contains(&settings.quiet_hours_end)
    {
        return Err("Тихі години задаються цілими годинами від 0 до 23.".to_string());
    }
    if settings.quiet_hours_enabled && settings.quiet_hours_start == settings.quiet_hours_end {
        return Err("Початок і кінець тихих годин мають відрізнятися.".to_string());
    }

    settings.header_text = normalize_optional_text(settings.header_text.as_deref(), 200);
    settings.footer_text = normalize_optional_text(settings.footer_text.as_deref(), 200);
    settings.custom_address_text =
        normalize_optional_text(settings.custom_address_text.as_deref(), 120);

    settings.date_prefix = normalize_optional_single_line(settings.date_prefix.as_deref(), 12);
    settings.address_prefix =
        normalize_optional_single_line(settings.address_prefix.as_deref(), 12);
    settings.group_prefix = normalize_optional_single_line(settings.group_prefix.as_deref(), 12);
    settings.outage_prefix = normalize_optional_single_line(settings.outage_prefix.as_deref(), 12);
    settings.possible_prefix =
        normalize_optional_single_line(settings.possible_prefix.as_deref(), 12);
    settings.info_prefix = normalize_optional_single_line(settings.info_prefix.as_deref(), 12);
    settings.update_time_prefix =
        normalize_optional_single_line(settings.update_time_prefix.as_deref(), 12);
    settings.no_outage_prefix =
        normalize_optional_single_line(settings.no_outage_prefix.as_deref(), 12);
    settings.no_data_prefix =
        normalize_optional_single_line(settings.no_data_prefix.as_deref(), 12);
    settings.total_outage_prefix =
        normalize_optional_single_line(settings.total_outage_prefix.as_deref(), 12);
    Ok(())
}

fn normalize_optional_text(value: Option<&str>, max_chars: usize) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

fn normalize_optional_single_line(value: Option<&str>, max_chars: usize) -> Option<String> {
    let cleaned = value?.replace(['\r', '\n'], " ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

#[must_use]
pub fn appearance_callback_fingerprint(row: &ChannelSubscriptionState, op: &str) -> String {
    let pa_json =
        serde_json::to_string(&row.post_appearance_settings).unwrap_or_else(|_| "null".into());
    manage_config_fingerprint_for_sub(row, &format!("pa-op:{op}:{pa_json}"))
}

#[must_use]
pub fn post_appearance_launch_fingerprint(row: &ChannelSubscriptionState) -> String {
    let pa_json =
        serde_json::to_string(&row.post_appearance_settings).unwrap_or_else(|_| "null".into());
    manage_config_fingerprint_for_sub(
        row,
        &format!(
            "post-appearance:{}:{pa_json}",
            row.group_key.as_deref().unwrap_or("")
        ),
    )
}

#[must_use]
pub fn manage_appearance_toggle_callback(
    row: &ChannelSubscriptionState,
    field: &str,
    desired: bool,
    page: i32,
) -> String {
    let bit = if desired { "1" } else { "0" };
    let op = format!("at:{field}:{bit}");
    format!(
        "manage:at:{}|{}|{field}:{bit}|{}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        appearance_callback_fingerprint(row, &op)
    )
}

#[must_use]
pub fn manage_appearance_preset_callback(
    row: &ChannelSubscriptionState,
    preset: &str,
    page: i32,
) -> String {
    let op = format!("ap:{preset}");
    format!(
        "manage:ap:{}|{}|{preset}|{}",
        compact_manage_selector(&row.subscription_id),
        page.max(0),
        appearance_callback_fingerprint(row, &op)
    )
}

#[must_use]
pub fn is_preset_match(s: &PostAppearanceSettings, preset: &str) -> bool {
    match preset {
        "std" => {
            s.show_date_line
                && s.show_address_line
                && s.show_group_line
                && s.show_outage_times_lines
                && s.show_outage_info_line
                && s.show_update_time_line
                && s.show_weekday
                && !s.show_outage_duration
                && !s.show_total_outage_hours
                && !s.multiline_intervals
                && !s.blank_line_between_sections
        }
        "list" => {
            s.show_date_line
                && s.show_address_line
                && s.show_group_line
                && s.show_outage_times_lines
                && s.show_outage_info_line
                && s.show_update_time_line
                && s.show_weekday
                && s.show_outage_duration
                && s.show_total_outage_hours
                && s.multiline_intervals
                && s.blank_line_between_sections
        }
        "cmp" => {
            s.show_date_line
                && !s.show_address_line
                && s.show_group_line
                && s.show_outage_times_lines
                && !s.show_outage_info_line
                && !s.show_update_time_line
                && !s.show_weekday
                && s.show_outage_duration
                && !s.show_total_outage_hours
                && !s.multiline_intervals
                && !s.blank_line_between_sections
        }
        "ch" => {
            s.show_date_line
                && s.show_address_line
                && s.show_group_line
                && s.show_outage_times_lines
                && s.show_outage_info_line
                && !s.show_update_time_line
                && s.show_weekday
                && s.show_outage_duration
                && s.show_total_outage_hours
                && s.multiline_intervals
                && s.blank_line_between_sections
        }
        _ => false,
    }
}

#[must_use]
pub fn detect_active_appearance_preset_label(s: &PostAppearanceSettings) -> &'static str {
    if is_preset_match(s, "list") {
        "📱 Наочний (списком)"
    } else if is_preset_match(s, "ch") {
        "🏢 Для каналу / ОСББ"
    } else if is_preset_match(s, "cmp") {
        "⚡ Компактний"
    } else if is_preset_match(s, "std") {
        "📋 Стандартний"
    } else {
        "⚙️ Власний"
    }
}

pub fn apply_preset_to_settings(s: &mut PostAppearanceSettings, preset: &str) {
    match preset {
        "imgstd" => s.image_template_id = "standard".to_string(),
        "imgnum" => s.image_template_id = "numeric".to_string(),
        "imgmin" => s.image_template_id = "minimal".to_string(),
        "imgdark" => s.image_template_id = "dark".to_string(),
        "imgcon" => s.image_template_id = "contrast".to_string(),
        "imgcmp" => s.image_template_id = "compact".to_string(),
        "imgbolt" => s.image_template_id = "bolt".to_string(),
        "imgtim" => s.image_template_id = "timeline".to_string(),
        "imgagn" => s.image_template_id = "agenda".to_string(),
        "imgday" | "imgrad" => s.image_template_id = "radial".to_string(),
        "imgmos" => s.image_template_id = "mosaic".to_string(),
        "std" => {
            s.show_date_line = true;
            s.show_address_line = true;
            s.show_group_line = true;
            s.show_outage_times_lines = true;
            s.show_outage_info_line = true;
            s.show_update_time_line = true;
            s.show_weekday = true;
            s.show_outage_duration = false;
            s.show_total_outage_hours = false;
            s.multiline_intervals = false;
            s.blank_line_between_sections = false;
        }
        "list" => {
            s.show_date_line = true;
            s.show_address_line = true;
            s.show_group_line = true;
            s.show_outage_times_lines = true;
            s.show_outage_info_line = true;
            s.show_update_time_line = true;
            s.show_weekday = true;
            s.show_outage_duration = true;
            s.show_total_outage_hours = true;
            s.multiline_intervals = true;
            s.blank_line_between_sections = true;
        }
        "cmp" => {
            s.show_date_line = true;
            s.show_address_line = false;
            s.show_group_line = true;
            s.show_outage_times_lines = true;
            s.show_outage_info_line = false;
            s.show_update_time_line = false;
            s.show_weekday = false;
            s.show_outage_duration = true;
            s.show_total_outage_hours = false;
            s.multiline_intervals = false;
            s.blank_line_between_sections = false;
        }
        "ch" => {
            s.show_date_line = true;
            s.show_address_line = true;
            s.show_group_line = true;
            s.show_outage_times_lines = true;
            s.show_outage_info_line = true;
            s.show_update_time_line = false;
            s.show_weekday = true;
            s.show_outage_duration = true;
            s.show_total_outage_hours = true;
            s.multiline_intervals = true;
            s.blank_line_between_sections = true;
        }
        _ => {}
    }
}

/// Prepares a signed post-appearance WebApp launch capability, persisting current state first
/// (`WebAppSubmissions.cs:277-302`).
pub async fn prepare_post_appearance_launch(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    url: &str,
    subscription: &ChannelSubscriptionState,
) -> BotResult<PreparedPostAppearanceLaunch> {
    save_state_snapshot(state, ports, config).await?;
    let now = Utc::now();
    let fingerprint = post_appearance_launch_fingerprint(subscription);
    let launch_id = TelegramWebAppLaunchToken::new_launch_id();
    let mut launch_url = webapp_url_build(
        url,
        &config.bot.bot_token,
        subscription.owner_user_id,
        Some(&subscription.subscription_id),
        Some(&launch_id),
        now,
    )?;

    let fragment = launch_url.split_once('#').map(|(_, f)| f).unwrap_or("");
    let encoded_token = fragment
        .split('&')
        .find_map(|part| part.strip_prefix("launch="))
        .ok_or_else(|| {
            BotLogicError::InvalidInput("Could not prepare the settings form.".into())
        })?;
    let identity =
        TelegramWebAppLaunchToken::try_validate(Some(encoded_token), &config.bot.bot_token, now)
            .ok_or_else(|| {
                BotLogicError::InvalidInput("Could not prepare the settings form.".into())
            })?;

    let editor_grant = issue_template_editor_grant(state, ports, config, subscription).await;
    if let Some(ref grant) = editor_grant {
        if let Ok(with_editor) = webapp_url_with_fragment_value(&launch_url, "editor", grant) {
            launch_url = with_editor;
        }
    }

    Ok(PreparedPostAppearanceLaunch {
        url: launch_url,
        fingerprint,
        identity,
        editor_grant,
    })
}

/// Registers a prepared launch in SQLite and retires any superseded launch message
/// (`WebAppSubmissions.cs:312-344`).
pub async fn activate_post_appearance_launch(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    launch: &PreparedPostAppearanceLaunch,
    message_id: Option<i32>,
) -> BotResult<()> {
    let db_path = config.state_db_path();
    let previous = ports
        .ops_store
        .issue_post_appearance_launch(
            &db_path,
            launch.identity.user_id,
            &launch.identity.subscription_id,
            &launch.identity.launch_id,
            &launch.fingerprint,
            launch.identity.expires_at_utc,
            message_id,
        )
        .await?;
    if let Some(prev_id) = previous.filter(|&id| id > 0 && Some(id) != message_id) {
        retire_inline_controls(ports, config, launch.identity.user_id, prev_id).await;
    }
    Ok(())
}

/// Renders the full post-appearance editor card (`PostAppearance.cs:262-398`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# post appearance handler signature"
)]
pub async fn render_manage_post_appearance(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    subscription: &ChannelSubscriptionState,
    edit_message_id: Option<i32>,
    notice: Option<&str>,
    return_list_page: i32,
) -> BotResult<()> {
    let normalized_page = return_list_page.max(0);
    let manage_target = build_manage_target_payload(&subscription.subscription_id, normalized_page);
    let tz = config.time_zone();
    let s = subscription
        .post_appearance_settings
        .clone()
        .unwrap_or_default();
    let active_preset = detect_active_appearance_preset_label(&s);
    let sample_preview = ScheduleCaptionBuilder::build_sample_preview(subscription, tz, Utc::now());

    let mut text = String::from("🎨 Вигляд поста\n");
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
    text.push_str(&format!("Активний шаблон: {active_preset}\n"));
    text.push_str(&format!(
        "Шаблон зображення: {}\n",
        image_template_label(Some(&s.image_template_id))
    ));
    if let Some(custom_addr) = s
        .custom_address_text
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        text.push_str(&format!(
            "Власна назва адреси: {}\n",
            sanitize_for_telegram_html(custom_addr)
        ));
    }
    if let Some(header) = s
        .header_text
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        text.push_str(&format!(
            "Заголовок: {}\n",
            sanitize_for_telegram_html(&truncate_text_for_message(header, 60))
        ));
    }
    if let Some(footer) = s
        .footer_text
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        text.push_str(&format!(
            "Підпис внизу: {}\n",
            sanitize_for_telegram_html(&truncate_text_for_message(footer, 60))
        ));
    }

    text.push_str("\nПопередній перегляд підпису:\n<pre>");
    text.push_str(&sanitize_for_telegram_html(&sample_preview));
    text.push_str("</pre>\n");
    text.push_str("Оберіть вигляд підпису та потрібні блоки кнопками нижче. Щоб вибрати дизайн зображення з попереднім переглядом або змінити тексти й емодзі, відкрийте візуальний конструктор.");

    let mut rows: Vec<Vec<InlineButton>> = Vec::new();
    let mut settings_launch: Option<PreparedPostAppearanceLaunch> = None;

    if config.bot.setup_web_app_enabled && !config.bot.setup_web_app_url.trim().is_empty() {
        if let Ok(post_settings_url) =
            webapp_url_for_settings(&config.bot.setup_web_app_url, &subscription.subscription_id)
        {
            if config.bot.setup_web_app_authentication_enabled {
                if let Ok(launch) = prepare_post_appearance_launch(
                    state,
                    ports,
                    config,
                    &post_settings_url,
                    subscription,
                )
                .await
                {
                    rows.push(vec![InlineButton::web_app(
                        "🌐 Візуальний конструктор (Web App)",
                        launch.url.clone(),
                    )]);
                    settings_launch = Some(launch);
                }
            } else {
                rows.push(vec![InlineButton::callback(
                    "🌐 Відкрити конструктор (Web App)",
                    format!("manage:aw:{manage_target}"),
                )]);
            }

            let grant = match settings_launch
                .as_ref()
                .and_then(|l| l.editor_grant.clone())
            {
                Some(g) => Some(g),
                None => issue_template_editor_grant(state, ports, config, subscription).await,
            };
            if let Some(editor_url) =
                build_template_editor_url(config, subscription, grant.as_deref())
            {
                rows.push(vec![InlineButton::url(
                    "🖌 Редактор шаблону зображення (сайт)",
                    editor_url,
                )]);
            }
        }
    }

    let chk = |cond: bool, label: &str| -> String {
        if cond {
            format!("✓ {label}")
        } else {
            label.to_string()
        }
    };

    rows.push(vec![
        InlineButton::callback(
            chk(is_preset_match(&s, "std"), "📋 Стандарт"),
            manage_appearance_preset_callback(subscription, "std", normalized_page),
        ),
        InlineButton::callback(
            chk(is_preset_match(&s, "list"), "📱 Списком"),
            manage_appearance_preset_callback(subscription, "list", normalized_page),
        ),
    ]);
    rows.push(vec![
        InlineButton::callback(
            chk(is_preset_match(&s, "cmp"), "⚡ Компактний"),
            manage_appearance_preset_callback(subscription, "cmp", normalized_page),
        ),
        InlineButton::callback(
            chk(is_preset_match(&s, "ch"), "🏢 Для каналу"),
            manage_appearance_preset_callback(subscription, "ch", normalized_page),
        ),
    ]);

    rows.push(vec![
        InlineButton::callback(
            chk(s.show_date_line, "📅 Дата"),
            manage_appearance_toggle_callback(
                subscription,
                "d",
                !s.show_date_line,
                normalized_page,
            ),
        ),
        InlineButton::callback(
            chk(s.show_address_line, "🏠 Адреса"),
            manage_appearance_toggle_callback(
                subscription,
                "a",
                !s.show_address_line,
                normalized_page,
            ),
        ),
        InlineButton::callback(
            chk(s.show_group_line, "🔌 Група"),
            manage_appearance_toggle_callback(
                subscription,
                "g",
                !s.show_group_line,
                normalized_page,
            ),
        ),
    ]);

    rows.push(vec![
        InlineButton::callback(
            chk(s.show_outage_times_lines, "🔴 Графік"),
            manage_appearance_toggle_callback(
                subscription,
                "o",
                !s.show_outage_times_lines,
                normalized_page,
            ),
        ),
        InlineButton::callback(
            chk(s.show_outage_info_line, "ℹ️ Інфо"),
            manage_appearance_toggle_callback(
                subscription,
                "i",
                !s.show_outage_info_line,
                normalized_page,
            ),
        ),
        InlineButton::callback(
            chk(s.show_update_time_line, "🕒 Оновлено"),
            manage_appearance_toggle_callback(
                subscription,
                "u",
                !s.show_update_time_line,
                normalized_page,
            ),
        ),
    ]);

    rows.push(vec![
        InlineButton::callback(
            chk(s.multiline_intervals, "📑 У стовпчик"),
            manage_appearance_toggle_callback(
                subscription,
                "m",
                !s.multiline_intervals,
                normalized_page,
            ),
        ),
        InlineButton::callback(
            chk(s.show_outage_duration, "⏳ Тривалість"),
            manage_appearance_toggle_callback(
                subscription,
                "dur",
                !s.show_outage_duration,
                normalized_page,
            ),
        ),
        InlineButton::callback(
            chk(s.show_total_outage_hours, "⏱ Сума год"),
            manage_appearance_toggle_callback(
                subscription,
                "tot",
                !s.show_total_outage_hours,
                normalized_page,
            ),
        ),
    ]);

    rows.push(vec![
        InlineButton::callback(
            chk(s.show_weekday, "📆 День тижня"),
            manage_appearance_toggle_callback(subscription, "w", !s.show_weekday, normalized_page),
        ),
        InlineButton::callback(
            chk(s.blank_line_between_sections, "↕️ Відступи між блоками"),
            manage_appearance_toggle_callback(
                subscription,
                "sp",
                !s.blank_line_between_sections,
                normalized_page,
            ),
        ),
    ]);

    rows.push(vec![
        InlineButton::callback(
            "🖼 Оновити пости в чаті",
            format!("manage:rephoto_sub:{manage_target}"),
        ),
        InlineButton::callback(
            "🔄 Скинути вигляд",
            manage_appearance_preset_callback(subscription, "rst", normalized_page),
        ),
    ]);

    rows.push(vec![
        InlineButton::callback(
            "⬅️ До налаштувань чату",
            format!("manage:open:{manage_target}"),
        ),
        InlineButton::callback("🏠 Головне меню", "manage:menu:0"),
    ]);

    let delivered = send_or_edit_inline_keyboard_result(
        state,
        ports,
        config,
        chat_id,
        edit_message_id,
        text.trim(),
        &rows,
    )
    .await?;

    if delivered.delivered {
        if let Some(launch) = settings_launch {
            let _ =
                activate_post_appearance_launch(ports, config, &launch, delivered.message_id).await;
        }
    }

    Ok(())
}

/// Applies a fingerprint-checked `manage:at:` appearance toggle (`PostAppearance.cs:400-498`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# post appearance handler signature"
)]
pub async fn apply_manage_appearance_toggle(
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

    let (row, page, fresh) = {
        let mut s = state.borrow_mut();
        let parts: Vec<&str> = payload.split('|').collect();
        let owned = parts
            .first()
            .and_then(|sel| find_owned_subscription_by_selector(&s, user_id, sel));
        let mut page = 0i32;
        let mut fresh = false;
        let mut field = String::new();
        let mut desired = false;

        if let Some(ref sub) = owned {
            if let [_, page_raw, field_bit, fp] = parts.as_slice() {
                if let Ok(p) = page_raw.parse::<i32>() {
                    if p >= 0 {
                        page = p;
                        if let Some((f, bit)) = field_bit.split_once(':') {
                            if matches!(
                                f,
                                "d" | "a"
                                    | "g"
                                    | "o"
                                    | "i"
                                    | "u"
                                    | "w"
                                    | "m"
                                    | "dur"
                                    | "tot"
                                    | "sp"
                            ) && matches!(bit, "0" | "1")
                            {
                                let expected =
                                    appearance_callback_fingerprint(sub, &format!("at:{f}:{bit}"));
                                if *fp == expected {
                                    field = f.to_string();
                                    desired = bit == "1";
                                    fresh = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        let updated_sub = if fresh {
            if let Some(sub_id) = owned.as_ref().map(|r| r.subscription_id.clone()) {
                if let Some(sub) = s.persistent.subscriptions.get_mut(&sub_id) {
                    let mut settings = sub.post_appearance_settings.clone().unwrap_or_default();
                    match field.as_str() {
                        "d" => settings.show_date_line = desired,
                        "a" => settings.show_address_line = desired,
                        "g" => settings.show_group_line = desired,
                        "o" => settings.show_outage_times_lines = desired,
                        "i" => settings.show_outage_info_line = desired,
                        "u" => settings.show_update_time_line = desired,
                        "w" => settings.show_weekday = desired,
                        "m" => settings.multiline_intervals = desired,
                        "dur" => settings.show_outage_duration = desired,
                        "tot" => settings.show_total_outage_hours = desired,
                        "sp" => settings.blank_line_between_sections = desired,
                        _ => {}
                    }
                    sub.post_appearance_settings = Some(settings);
                    sub.updated_at_utc = Utc::now();
                    let cloned = sub.clone();
                    s.state_dirty = true;
                    s.publish_snapshot();
                    Some(cloned)
                } else {
                    owned
                }
            } else {
                owned
            }
        } else {
            owned
        };

        (updated_sub, page, fresh)
    };

    if !fresh {
        if let Some(ref sub) = row {
            render_manage_post_appearance(
                state,
                ports,
                config,
                chat_id,
                sub,
                message_id,
                Some("Картка вигляду поста вже оновилася. Перевірте актуальні налаштування."),
                page.max(0),
            )
            .await?;
        } else {
            refresh_stale_manage_callback(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                None,
                page.max(0),
            )
            .await?;
        }
        return Ok(());
    }

    if let Some(ref sub) = row {
        render_manage_post_appearance(
            state,
            ports,
            config,
            chat_id,
            sub,
            message_id,
            Some("Вигляд поста оновлено."),
            page,
        )
        .await?;
    }
    Ok(())
}

/// Applies a fingerprint-checked `manage:ap:` appearance preset (`PostAppearance.cs:500-614`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# post appearance handler signature"
)]
pub async fn apply_manage_appearance_preset(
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

    let (row, page, fresh, preset) = {
        let mut s = state.borrow_mut();
        let parts: Vec<&str> = payload.split('|').collect();
        let owned = parts
            .first()
            .and_then(|sel| find_owned_subscription_by_selector(&s, user_id, sel));
        let mut page = 0i32;
        let mut fresh = false;
        let mut preset = String::new();

        if let Some(ref sub) = owned {
            if let [_, page_raw, preset_raw, fp] = parts.as_slice() {
                if let Ok(p) = page_raw.parse::<i32>() {
                    if p >= 0
                        && matches!(
                            *preset_raw,
                            "std"
                                | "list"
                                | "cmp"
                                | "ch"
                                | "rst"
                                | "imgstd"
                                | "imgnum"
                                | "imgmin"
                                | "imgdark"
                                | "imgcon"
                                | "imgcmp"
                                | "imgbolt"
                                | "imgtim"
                                | "imgagn"
                                | "imgday"
                                | "imgrad"
                                | "imgmos"
                        )
                    {
                        page = p;
                        let expected =
                            appearance_callback_fingerprint(sub, &format!("ap:{preset_raw}"));
                        if *fp == expected {
                            preset = (*preset_raw).to_string();
                            fresh = true;
                        }
                    }
                }
            }
        }

        let updated_sub = if fresh {
            if let Some(sub_id) = owned.as_ref().map(|r| r.subscription_id.clone()) {
                if let Some(sub) = s.persistent.subscriptions.get_mut(&sub_id) {
                    if preset == "rst" {
                        // Preserve quiet hours when resetting post look (`PostAppearance.cs:540-548`).
                        let quiet = sub.post_appearance_settings.as_ref().and_then(|pa| {
                            pa.quiet_hours_enabled.then(|| PostAppearanceSettings {
                                quiet_hours_enabled: true,
                                quiet_hours_start: pa.quiet_hours_start,
                                quiet_hours_end: pa.quiet_hours_end,
                                ..PostAppearanceSettings::default()
                            })
                        });
                        sub.post_appearance_settings = quiet;
                    } else {
                        let mut settings = sub.post_appearance_settings.clone().unwrap_or_default();
                        apply_preset_to_settings(&mut settings, &preset);
                        sub.post_appearance_settings = Some(settings);
                    }
                    sub.updated_at_utc = Utc::now();
                    let cloned = sub.clone();
                    s.state_dirty = true;
                    s.publish_snapshot();
                    Some(cloned)
                } else {
                    owned
                }
            } else {
                owned
            }
        } else {
            owned
        };

        (updated_sub, page, fresh, preset)
    };

    if !fresh {
        if let Some(ref sub) = row {
            render_manage_post_appearance(
                state,
                ports,
                config,
                chat_id,
                sub,
                message_id,
                Some("Картка вигляду поста вже оновилася. Перевірте актуальні налаштування."),
                page.max(0),
            )
            .await?;
        } else {
            refresh_stale_manage_callback(
                state,
                ports,
                config,
                chat_id,
                user_id,
                message_id,
                None,
                page.max(0),
            )
            .await?;
        }
        return Ok(());
    }

    let notice = match preset.as_str() {
        "imgstd" => "Зображення графіка: Kyiv Digital (стандартний). Для вже надісланого графіка натисніть «Оновити графік».",
        "imgnum" => "Зображення графіка: Kyiv Digital, групи колонками. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgmin" => "Зображення графіка: світлий мінімалізм. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgdark" => "Зображення графіка: темний. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgcon" => "Зображення графіка: високий контраст. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgcmp" => "Зображення графіка: компактна таблиця. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgbolt" => "Зображення графіка: стиль ДТЕК. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgtim" => "Зображення графіка: часові смуги. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgagn" => "Зображення графіка: список інтервалів. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgday" | "imgrad" => "Зображення графіка: радіальний графік. Для вже надісланого графіка натисніть «Оновити графік».",
        "imgmos" => "Зображення графіка: мозаїка годин. Для вже надісланого графіка натисніть «Оновити графік».",
        "rst" => "Вигляд поста скинуто до стандартного (усі власні тексти та емодзі очищено).",
        "list" => "Застосовано шаблон «Наочний (списком)».",
        "cmp" => "Застосовано шаблон «Компактний».",
        "ch" => "Застосовано шаблон «Для каналу / ОСББ».",
        _ => "Застосовано стандартний шаблон.",
    };

    if let Some(ref sub) = row {
        render_manage_post_appearance(
            state,
            ports,
            config,
            chat_id,
            sub,
            message_id,
            Some(notice),
            page,
        )
        .await?;
    }
    Ok(())
}

/// Sends a dedicated WebApp launch button message for post settings (`PostAppearance.cs:616-682`).
#[expect(
    clippy::too_many_arguments,
    reason = "Matches C# post appearance handler signature"
)]
pub async fn send_manage_appearance_legacy_webapp(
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
        let s = state.borrow();
        find_owned_subscription_by_selector(&s, user_id, &selector)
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

    if !config.bot.setup_web_app_enabled || config.bot.setup_web_app_url.trim().is_empty() {
        render_manage_post_appearance(
            state,
            ports,
            config,
            chat_id,
            &subscription,
            message_id,
            Some("Web App не налаштовано. Використовуйте перемикачі та шаблони нижче."),
            return_page,
        )
        .await?;
        return Ok(());
    }

    let Ok(post_settings_url) =
        webapp_url_for_settings(&config.bot.setup_web_app_url, &subscription.subscription_id)
    else {
        render_manage_post_appearance(
            state,
            ports,
            config,
            chat_id,
            &subscription,
            message_id,
            Some("Не вдалося надіслати кнопку Web App. Використовуйте перемикачі на цій картці."),
            return_page,
        )
        .await?;
        return Ok(());
    };

    let launch = match prepare_post_appearance_launch(
        state,
        ports,
        config,
        &post_settings_url,
        &subscription,
    )
    .await
    {
        Ok(l) => l,
        Err(_) => {
            render_manage_post_appearance(
                state,
                ports,
                config,
                chat_id,
                &subscription,
                message_id,
                Some(
                    "Не вдалося надіслати кнопку Web App. Використовуйте перемикачі на цій картці.",
                ),
                return_page,
            )
            .await?;
            return Ok(());
        }
    };

    let prompt = format!(
        "⚙️ Налаштуйте сповіщення та вигляд графіків для:\n🏠 {}",
        sanitize_for_telegram_html(&subscription.address_label)
    );
    let rows = vec![vec![InlineButton::web_app(
        "Відкрити налаштування",
        launch.url.clone(),
    )]];
    let send_res = ports
        .telegram
        .send_inline_keyboard(
            &config.bot.bot_token,
            chat_id,
            &prompt,
            &rows,
            SendLane::Interactive,
        )
        .await?;

    if send_res.success {
        activate_post_appearance_launch(ports, config, &launch, send_res.message_id).await?;
    } else {
        render_manage_post_appearance(
            state,
            ports,
            config,
            chat_id,
            &subscription,
            message_id,
            Some("Не вдалося надіслати кнопку Web App. Використовуйте перемикачі на цій картці."),
            return_page,
        )
        .await?;
    }
    Ok(())
}

/// Parses a `postAppearanceSettings` WebApp payload (`HostedService.cs:14298-14341`).
#[must_use]
pub fn try_parse_post_appearance_webapp_data(
    raw_data: &str,
) -> Option<(String, PostAppearanceWebAppUpdate)> {
    let root = crate::fsm::webapp::parse_json_unique_keys(raw_data).ok()?;
    if !root.is_object() {
        return None;
    }
    let kind = try_read_json_str(&root, "type")?;
    if !kind.eq_ignore_ascii_case("postAppearanceSettings") {
        return None;
    }
    let sub_id = try_read_json_str(&root, "subscriptionId").filter(|s| !s.is_empty())?;
    let settings_el = root.get("settings")?.as_object()?;
    let update = PostAppearanceWebAppUpdate::from_json_value(&Value::Object(settings_el.clone()))?;
    Some((sub_id, update))
}

/// Applies a `postAppearanceSettings` WebApp update transactionally with rollback on error
/// (`HostedService.cs:14343-14462`).
pub async fn handle_post_appearance_webapp_data(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    subscription_id: &str,
    mut update: PostAppearanceWebAppUpdate,
) -> BotResult<bool> {
    enum ApplyOutcome {
        NotOwned,
        ValidationError(String),
        Applied {
            previous_appearance: Box<Option<PostAppearanceSettings>>,
            previous_updated_at: chrono::DateTime<Utc>,
        },
    }

    let outcome = {
        let mut s = state.borrow_mut();
        match s.persistent.subscriptions.get_mut(subscription_id) {
            Some(sub) if sub.owner_user_id == user_id => {
                let prev_pa = sub.post_appearance_settings.clone();
                let prev_upd = sub.updated_at_utc;
                update.inherit_omitted_image_template_fields(prev_pa.as_ref());
                match normalize_post_appearance_settings(
                    &mut update.settings,
                    ports.renderer.as_ref(),
                ) {
                    Ok(()) => {
                        sub.post_appearance_settings = Some(update.settings.clone());
                        sub.updated_at_utc = Utc::now();
                        s.state_dirty = true;
                        s.mark_pending_webapp_submission_accepted();
                        ApplyOutcome::Applied {
                            previous_appearance: Box::new(prev_pa),
                            previous_updated_at: prev_upd,
                        }
                    }
                    Err(err) => ApplyOutcome::ValidationError(err),
                }
            }
            _ => ApplyOutcome::NotOwned,
        }
    };

    let (previous_appearance, previous_updated_at) = match outcome {
        ApplyOutcome::NotOwned => {
            let _ = send_private_text_safe(
                state,
                ports,
                config,
                chat_id,
                "Підписку не знайдено або доступ втрачено.",
                false,
            )
            .await?;
            return Ok(false);
        }
        ApplyOutcome::ValidationError(err) => {
            let _ = send_private_text_safe(state, ports, config, chat_id, &err, false).await?;
            return Ok(false);
        }
        ApplyOutcome::Applied {
            previous_appearance,
            previous_updated_at,
        } => (*previous_appearance, previous_updated_at),
    };

    if let Err(err) = save_state_snapshot(state, ports, config).await {
        let mut s = state.borrow_mut();
        if let Some(sub) = s.persistent.subscriptions.get_mut(subscription_id) {
            sub.post_appearance_settings = previous_appearance;
            sub.updated_at_utc = previous_updated_at;
        }
        s.discard_pending_webapp_submission_accepted();
        s.state_dirty = true;
        s.publish_snapshot();
        return Err(err);
    }

    let current_sub = {
        let s = state.borrow();
        s.persistent.subscriptions.get(subscription_id).cloned()
    };
    let Some(subscription) = current_sub else {
        return Ok(true);
    };

    let tz = config.time_zone();
    let sample_preview =
        ScheduleCaptionBuilder::build_sample_preview(&subscription, tz, Utc::now());
    let refresh_notice = if has_post_appearance_changed(
        previous_appearance.as_ref(),
        subscription.post_appearance_settings.as_ref(),
    ) {
        Some(queue_template_refresh(state, ports, config, &subscription).await)
    } else {
        None
    };

    let addr_display = if subscription.address_label.trim().is_empty() {
        subscription_id
    } else {
        &subscription.address_label
    };
    let mut confirmation = format!(
        "✅ Налаштування вигляду поста збережено для:\n🏠 {}",
        sanitize_for_telegram_html(addr_display)
    );
    if let Some(ref refresh) = refresh_notice {
        confirmation.push('\n');
        confirmation.push_str(&sanitize_for_telegram_html(refresh));
    }
    confirmation.push_str("\n\nПопередній перегляд:\n<pre>");
    confirmation.push_str(&sanitize_for_telegram_html(&sample_preview));
    confirmation.push_str("</pre>");

    let target_payload = build_manage_target_payload(&subscription.subscription_id, 0);
    let open_cb = format!("manage:open:{target_payload}");
    let appearance_cb = format!("manage:appearance:{target_payload}");
    let rephoto_cb = format!("manage:rephoto_sub:{target_payload}");

    if open_cb.len() <= 64 && appearance_cb.len() <= 64 && rephoto_cb.len() <= 64 {
        let rows = vec![
            vec![
                InlineButton::callback("🖼 Оновити пости в чаті", rephoto_cb),
                InlineButton::callback("🎨 Вигляд поста", appearance_cb),
            ],
            vec![
                InlineButton::callback("⚙️ До налаштувань чату", open_cb),
                InlineButton::callback("🏠 Головне меню", "manage:menu:0"),
            ],
        ];
        let _ =
            send_or_edit_inline_keyboard(state, ports, config, chat_id, None, &confirmation, &rows)
                .await?;
    } else {
        let _ = send_private_text_safe(state, ports, config, chat_id, &confirmation, false).await?;
    }
    Ok(true)
}
