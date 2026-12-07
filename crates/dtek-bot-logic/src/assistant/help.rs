//! Local deterministic assistant help, subscription-aware assistant help,
//! and mid-setup contextual help that preserves the active `SetupSessionState`.
//!
//! Ported from `TelegramChannelOutageBotHostedService.AssistantLocalHelp.cs`
//! and `TelegramChannelOutageBotHostedService.AssistantSubscriptionHelp.cs`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

use chrono::Utc;
use regex::Regex;
use uuid::Uuid;

use dtek_core::models::{AssistantAddressReply, SetupStep};
use dtek_core::regions::source_id_for_region;

use crate::assistant::{
    proposals::deliver_assistant_reply, send_private_text_safe, AssistantRuntime,
};
use crate::error::BotResult;
use crate::fingerprints::data_api_settlement;
use crate::outage_text::build_manual_group_label;
use crate::parsing::{
    compact_manage_selector, sanitize_for_telegram_html, MAIN_MENU_MANAGE_BUTTON,
    MAIN_MENU_SETTINGS_BUTTON,
};
use crate::ports::{BotPorts, BotRuntimeConfig, FunnelStage, InlineButton, SendLane};
use crate::state::BotRuntimeState;

/// Local deterministic help categories handled without invoking OpenAI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalAssistantHelpKind {
    DeleteAddress,
    AddAddress,
    Channel,
    Notifications,
    NextStep,
    BotUsage,
    Clarify,
    PowerObservation,
}

fn re_power_observation() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:о\s+)?(?:свет уже дали|світло вже є)$").ok())
        .as_ref()
}

fn re_polite_prefix() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?:підкажи|підкажіть|скажи|скажіть|подскажи|подскажите|будь ласка|пожалуйста)\s+)+").ok()
    })
    .as_ref()
}

fn re_polite_suffix() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+(?:будь ласка|пожалуйста)$").ok())
        .as_ref()
}

fn re_next_step() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:а\s+)?(?:як це зробити|как это сделать|що (?:там )?(?:натискати|нажимати|натиснути)|что (?:там )?(?:нажать|нажимать)|що робити далі|что делать дальше)$").ok()
    })
    .as_ref()
}

fn re_notifications_direct() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:повідомляй|сповіщай|повідомляйте|сповіщайте)(?: (?:мене|мені))?(?: про зміни(?: в графіку| графіка)?)?$").ok()
    })
    .as_ref()
}

fn re_how_prefix() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:як|как)\s+(?:(?:мені|мне|нам|можна|можно)\s+)?").ok())
        .as_ref()
}

fn re_in_bot_suffix() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+(?:(?:в|у)\s+(?:цьому\s+)?боті|в\s+(?:этом\s+)?боте)$").ok())
        .as_ref()
}

fn re_delete_action() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:видалити|прибрати|удалить)\s+(?:(?:мою|свою|збережену|свой|сохраненный|сохранённый)\s+)?(?:адресу|адреси|адрес)$").ok()
    })
    .as_ref()
}

fn re_add_action() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:додати|підключити|добавить|подключить)\s+(?:(?:мою|свою|нову|новый|свой)\s+)?(?:адресу|адрес)$").ok()
    })
    .as_ref()
}

fn re_channel_action() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?:додати|підключити|добавить|подключить)\s+(?:канал|групу|группу)|(?:додати|підключити|добавить|подключить)\s+(?:бота|адресу|адрес)\s+(?:в|у|до)\s+(?:канал|каналу|групу|групи|группу)|(?:налаштувати|настроить)\s+бота\s+для\s+(?:каналу|групи|канала|группы))$").ok()
    })
    .as_ref()
}

fn re_notifications_action() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:увімкнути|ввімкнути|вимкнути|налаштувати|включить|выключить|настроить)\s+(?:сповіщення|повідомлення|уведомления)$").ok()
    })
    .as_ref()
}

/// Classifies exact local how-to / clarification / power-observation phrases without calling OpenAI.
#[must_use]
pub fn classify_local_assistant_help(question: &str) -> Option<LocalAssistantHelpKind> {
    let trimmed = question.trim();
    if trimmed.is_empty() {
        return None;
    }

    let char_len = trimmed.chars().count();
    let has_alnum = trimmed.chars().any(char::is_alphanumeric);
    let has_punct = trimmed
        .chars()
        .any(|c| !c.is_alphanumeric() && !c.is_whitespace());
    if char_len <= 48 && !has_alnum && has_punct {
        return Some(LocalAssistantHelpKind::Clarify);
    }

    if char_len > 180 || trimmed.chars().any(|c| c.is_numeric()) {
        return None;
    }

    let mut cleaned = String::with_capacity(trimmed.len());
    for ch in trimmed.to_lowercase().chars() {
        if ch.is_alphabetic() || ch.is_whitespace() {
            cleaned.push(ch);
        } else {
            cleaned.push(' ');
        }
    }
    let mut text = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");

    if !trimmed.contains('?')
        && !trimmed.contains('？')
        && re_power_observation().is_some_and(|re| re.is_match(&text))
    {
        return Some(LocalAssistantHelpKind::PowerObservation);
    }

    if let Some(re) = re_polite_prefix() {
        text = re.replace(&text, "").trim().to_string();
    }
    if let Some(re) = re_polite_suffix() {
        text = re.replace(&text, "").trim().to_string();
    }

    if re_next_step().is_some_and(|re| re.is_match(&text)) {
        return Some(LocalAssistantHelpKind::NextStep);
    }
    if re_notifications_direct().is_some_and(|re| re.is_match(&text)) {
        return Some(LocalAssistantHelpKind::Notifications);
    }
    if matches!(
        text.as_str(),
        "хочу сповіщення"
            | "хочу отримувати сповіщення"
            | "хочу уведомления"
            | "що робити далі щоб приходили зміни в графіку без нагадувань"
    ) {
        return Some(LocalAssistantHelpKind::Notifications);
    }
    if matches!(
        text.as_str(),
        "допомога"
            | "довідка"
            | "що вміє бот"
            | "що може бот"
            | "что умеет бот"
            | "як користуватися ботом"
            | "як користуватись ботом"
            | "как пользоваться ботом"
    ) {
        return Some(LocalAssistantHelpKind::BotUsage);
    }

    if !text.starts_with("як ") && !text.starts_with("как ") {
        return None;
    }

    let mut action = match re_how_prefix() {
        Some(re) => re.replace(&text, "").trim().to_string(),
        None => text,
    };
    if let Some(re) = re_in_bot_suffix() {
        action = re.replace(&action, "").trim().to_string();
    }

    if re_delete_action().is_some_and(|re| re.is_match(&action)) {
        return Some(LocalAssistantHelpKind::DeleteAddress);
    }
    if re_add_action().is_some_and(|re| re.is_match(&action)) {
        return Some(LocalAssistantHelpKind::AddAddress);
    }
    if re_channel_action().is_some_and(|re| re.is_match(&action)) {
        return Some(LocalAssistantHelpKind::Channel);
    }
    if re_notifications_action().is_some_and(|re| re.is_match(&action)) {
        return Some(LocalAssistantHelpKind::Notifications);
    }

    None
}

/// Handles local deterministic assistant help questions outside active setup/broadcast flows.
pub async fn try_handle_local_assistant_help(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    question: &str,
) -> BotResult<bool> {
    if user_id <= 0 || chat_id != user_id {
        return Ok(false);
    }
    {
        let st = state.borrow();
        if st
            .persistent
            .setup_sessions
            .contains_key(&user_id.to_string())
            || st.pending_admin_broadcasts.contains_key(&user_id)
        {
            return Ok(false);
        }
    }

    let Some(kind) = classify_local_assistant_help(question) else {
        return Ok(false);
    };

    assistant.borrow_mut().cancel_user_in_flight(user_id);
    ports.assistant.cancel_user_requests(user_id);

    if matches!(
        kind,
        LocalAssistantHelpKind::Notifications
            | LocalAssistantHelpKind::NextStep
            | LocalAssistantHelpKind::AddAddress
    ) && try_handle_assistant_subscription_help(
        state, assistant, ports, config, chat_id, user_id, kind,
    )
    .await?
    {
        return Ok(true);
    }

    if kind == LocalAssistantHelpKind::NextStep {
        return Ok(false);
    }

    let data_api_enabled = config.data_api_configured();
    let addresses_cb = if data_api_enabled {
        "shared:list:0"
    } else {
        "manage:list:0"
    };

    let text = match kind {
        LocalAssistantHelpKind::DeleteAddress if data_api_enabled => {
            "Відкрийте «Мої адреси», оберіть потрібну адресу → «🗑 Видалити» та підтвердьте видалення адреси. Надсилання за цією адресою у пов’язані чати припиниться; уже надіслані повідомлення залишаться."
        }
        LocalAssistantHelpKind::DeleteAddress => {
            "Відкрийте «Мої адреси», оберіть потрібне підключення → «Налаштування в чаті» або «Інші дії та налаштування» → «🗑 Прибрати надсилання» та підтвердьте дію. Інші підключення залишаться."
        }
        LocalAssistantHelpKind::AddAddress => {
            "Відкрийте «Налаштування» → «Нове підключення». Майстер допоможе обрати адресу, куди надсилати графіки та які сповіщення отримувати."
        }
        LocalAssistantHelpKind::Channel => {
            "Додайте бота до потрібного каналу або групи й надайте необхідні права. Потім відкрийте «Налаштування» → «Нове підключення», оберіть адресу та канал або групу. Майстер покаже код для підтвердження підключення в цьому чаті."
        }
        LocalAssistantHelpKind::Notifications => {
            "Щоб підключити сповіщення в цьому чаті, напишіть місто або область, вулицю й номер будинку або регіон і номер групи. Я перевірю вибір і покажу кнопку «🔔 Повідомляти тут». Якщо підключень кілька, оберіть потрібне в «Моїх адресах» нижче — там можна змінити його сповіщення."
        }
        LocalAssistantHelpKind::Clarify => {
            "Напишіть питання словами або вкажіть адресу. Наприклад: «Коли найближче відключення?» чи «Як видалити адресу?». Свої збережені адреси можна відкрити кнопкою нижче."
        }
        LocalAssistantHelpKind::PowerObservation => {
            "Зрозумів, за вашим повідомленням світло вже з’явилося. Дані постачальника можуть оновлюватися із затримкою."
        }
        LocalAssistantHelpKind::BotUsage | LocalAssistantHelpKind::NextStep => {
            "Бот показує графіки відключень і надсилає сповіщення в особистий чат, канали та групи. Адреси відкриваються через «Мої адреси», нове підключення — через «Налаштування». Помічнику можна написати адресу або питання про світло звичайним повідомленням."
        }
    };

    let mut rows = Vec::new();
    if matches!(
        kind,
        LocalAssistantHelpKind::AddAddress | LocalAssistantHelpKind::Channel
    ) {
        rows.push(vec![InlineButton::callback(
            "✨ Нове підключення",
            "manage:add:0",
        )]);
    }
    rows.push(vec![InlineButton::callback(
        MAIN_MENU_MANAGE_BUTTON,
        addresses_cb,
    )]);
    rows.push(vec![InlineButton::callback(
        MAIN_MENU_SETTINGS_BUTTON,
        "manage:settings:0",
    )]);
    rows.push(vec![InlineButton::callback(
        "🏠 Головне меню",
        "manage:menu:0",
    )]);

    let delivered = if kind == LocalAssistantHelpKind::PowerObservation {
        send_private_text_safe(ports, config, chat_id, text)
            .await?
            .success
    } else {
        ports
            .telegram
            .send_inline_keyboard(
                &config.bot.bot_token,
                chat_id,
                text,
                &rows,
                SendLane::Interactive,
            )
            .await?
            .success
    };

    let funnel_id = Uuid::new_v4().to_string();
    ports.assistant.log_funnel_event(
        FunnelStage::ReplyDelivered,
        user_id,
        chat_id,
        &funnel_id,
        Some("help"),
        None,
        delivered,
    );

    Ok(true)
}

/// Subscription-aware contextual help when the user has a pending proposal or existing subscription.
pub async fn try_handle_assistant_subscription_help(
    state: &Rc<RefCell<BotRuntimeState>>,
    assistant: &Rc<RefCell<AssistantRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
    kind: LocalAssistantHelpKind,
) -> BotResult<bool> {
    let now = Utc::now();
    let (address, group) = {
        let rt = assistant.borrow();
        let addr = rt
            .address_proposals
            .get(&user_id)
            .filter(|p| p.chat_id == chat_id && p.expires_at_utc > now)
            .map(|p| p.address.clone());
        let grp = rt
            .group_proposals
            .get(&user_id)
            .filter(|p| p.chat_id == chat_id && p.expires_at_utc > now)
            .map(|p| p.group.clone());
        (addr, grp)
    };

    if kind == LocalAssistantHelpKind::AddAddress && address.is_none() && group.is_none() {
        return Ok(false);
    }

    let user_chat_str = user_id.to_string();
    let matching_connection = {
        let st = state.borrow();
        let owned = st.owned_subscriptions(user_id);
        let mut candidates: Vec<_> = owned
            .iter()
            .filter(|row| {
                if let Some(ref addr) = address {
                    source_id_for_region(&row.region_id) == Some(addr.source_id.as_str())
                        && data_api_settlement(&row.region_id, &row.city) == addr.settlement
                        && row.street == addr.street
                        && row.house == addr.building
                } else if let Some(ref grp) = group {
                    source_id_for_region(&row.region_id) == Some(grp.source_id.as_str())
                        && row.house.trim().is_empty()
                        && row.manual_group_key.as_deref().or(row.group_key.as_deref())
                            == Some(grp.group.as_str())
                } else {
                    owned.len() == 1
                }
            })
            .filter(|row| {
                (address.is_none() && group.is_none()) || row.channel_chat_id == user_chat_str
            })
            .cloned()
            .collect();
        candidates.sort_by_key(|row| usize::from(row.channel_chat_id != user_chat_str));
        candidates.into_iter().next()
    };

    if address.is_none() && group.is_none() && matching_connection.is_none() {
        return Ok(false);
    }

    let funnel_id = Uuid::new_v4().to_string();
    let delivered = if let Some(connection) = matching_connection {
        let here = connection.channel_chat_id == user_chat_str;
        let raw_label = if !connection.address_label.trim().is_empty() {
            connection.address_label.as_str()
        } else if let Some(gl) = connection
            .group_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            gl
        } else {
            connection
                .group_key
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Ваше підключення")
        };
        let label = sanitize_for_telegram_html(raw_label);

        let paused_live = {
            let st = state.borrow();
            st.data_api_live_subscriptions
                .get(&connection.subscription_id)
                .filter(|live| !live.enabled || !live.monitoring_active)
                .cloned()
        };

        let status = if let Some(ref live) = paused_live {
            if !live.enabled {
                "Адресу призупинено. Увімкніть її в «Моїх адресах», щоб отримувати оновлення."
            } else {
                "Збір даних адреси призупинено адміністратором. Оновлення надійдуть після відновлення збору."
            }
        } else if !connection.enabled {
            "Надсилання на паузі. Відкрийте налаштування цього підключення, щоб відновити його."
        } else if connection.notify_on_schedule_changes {
            "Сповіщення про зміни графіка увімкнено. Коли надійде новий графік, бот повідомить автоматично."
        } else {
            "Надсилання графіків увімкнено, але сповіщення про зміни графіка вимкнено. Їх можна увімкнути в налаштуваннях цього підключення."
        };

        let where_text = if here {
            "Це підключення вже збережено для цього чату. "
        } else {
            "Це підключення вже збережено для вашого каналу або групи. "
        };
        let text = format!("{label}\n{where_text}{status}\nДодавати його повторно не потрібно.");

        let mut rows = Vec::new();
        if let Some(live) = paused_live {
            rows.push(vec![InlineButton::callback(
                "📋 Відкрити цю адресу",
                format!("shared:open:{}|0", live.id),
            )]);
        } else if !connection.enabled {
            rows.push(vec![InlineButton::callback(
                "▶️ Відновити надсилання",
                format!(
                    "manage:e:{}|0|1",
                    compact_manage_selector(&connection.subscription_id)
                ),
            )]);
        } else if !connection.notify_on_schedule_changes {
            rows.push(vec![InlineButton::callback(
                "🔔 Увімкнути зміни графіка",
                format!(
                    "manage:ns:{}|0|1",
                    compact_manage_selector(&connection.subscription_id)
                ),
            )]);
        }
        rows.push(vec![InlineButton::callback(
            "⚙️ Налаштування цього підключення",
            format!(
                "manage:details:{}|0",
                compact_manage_selector(&connection.subscription_id)
            ),
        )]);
        rows.push(vec![InlineButton::callback(
            MAIN_MENU_MANAGE_BUTTON,
            if config.data_api_configured() {
                "shared:list:0"
            } else {
                "manage:list:0"
            },
        )]);

        ports
            .telegram
            .send_inline_keyboard(
                &config.bot.bot_token,
                chat_id,
                &text,
                &rows,
                SendLane::Interactive,
            )
            .await?
            .success
    } else {
        let label = if let Some(ref addr) = address {
            [
                addr.settlement.as_str(),
                addr.street.as_str(),
                addr.building.as_str(),
            ]
            .into_iter()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
        } else if let Some(ref grp) = group {
            build_manual_group_label(&grp.group)
        } else {
            String::new()
        };

        let text = format!(
            "{}\nЩоб отримувати сповіщення в цьому чаті, натисніть «🔔 Повідомляти тут» нижче. Вибір уже заповнено; залишиться перевірити й підтвердити його.",
            sanitize_for_telegram_html(&label)
        );
        let synthetic_reply = AssistantAddressReply {
            text: text.clone(),
            address,
            group,
            choices: None,
            clear_previous_actions: false,
        };
        let ctx = crate::assistant::AssistantContext {
            state,
            assistant,
            ports,
            config,
        };
        deliver_assistant_reply(ctx, chat_id, user_id, &text, &synthetic_reply, None).await?
    };

    ports.assistant.log_funnel_event(
        FunnelStage::ReplyDelivered,
        user_id,
        chat_id,
        &funnel_id,
        Some("help"),
        None,
        delivered,
    );

    Ok(true)
}

/// Answers user help questions asked mid-setup WITHOUT destroying the active `SetupSessionState`.
pub async fn try_handle_setup_help(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    user_id: i64,
    question: &str,
) -> BotResult<bool> {
    let Some(kind) = classify_local_assistant_help(question) else {
        return Ok(false);
    };

    let session_snapshot = {
        let mut st = state.borrow_mut();
        let key = user_id.to_string();
        if let Some(session) = st.persistent.setup_sessions.get_mut(&key) {
            session.updated_at_utc = Utc::now();
            let cloned = session.clone();
            st.state_dirty = true;
            Some(cloned)
        } else {
            None
        }
    };

    let Some(session) = session_snapshot else {
        return Ok(false);
    };

    let step_hint = describe_setup_step_hint(session.step);
    let reply = match kind {
        LocalAssistantHelpKind::NextStep | LocalAssistantHelpKind::Notifications => {
            format!(
                "Ви зараз у майстрі підключення ({step_hint}).\nПродовжіть цей крок або натисніть /cancel, щоб скасувати налаштування."
            )
        }
        LocalAssistantHelpKind::Channel => {
            format!(
                "Щоб підключити канал або групу, додайте бота адміністратором до потрібного чату та продовжіть майстер.\nПоточний крок: {step_hint}."
            )
        }
        LocalAssistantHelpKind::DeleteAddress => {
            format!(
                "Видалити збережену адресу можна у «Мої адреси» після завершення поточного налаштування (або натисніть /cancel).\nПоточний крок: {step_hint}."
            )
        }
        LocalAssistantHelpKind::Clarify | LocalAssistantHelpKind::BotUsage => {
            format!(
                "Зараз відкрито майстер підключення: {step_hint}.\nНадішліть дані для цього кроку або /cancel для виходу."
            )
        }
        LocalAssistantHelpKind::AddAddress => {
            format!("Майстер додавання адреси вже відкрито: {step_hint}.")
        }
        LocalAssistantHelpKind::PowerObservation => {
            format!(
                "Зрозумів, світло вже з’явилося. Ваше налаштування збережено — поточний крок: {step_hint}."
            )
        }
    };

    let delivered = send_private_text_safe(ports, config, session.chat_id, &reply)
        .await?
        .success;

    if let Some(ref funnel_id) = session.assistant_funnel_id {
        ports.assistant.log_funnel_event(
            FunnelStage::ActionsShown,
            session.user_id,
            session.chat_id,
            funnel_id,
            Some(if session.group_only_setup {
                "group"
            } else {
                "address"
            }),
            None,
            delivered,
        );
    }

    Ok(true)
}

fn describe_setup_step_hint(step: SetupStep) -> &'static str {
    match step {
        SetupStep::AwaitRegion => "оберіть регіон",
        SetupStep::AwaitRegionMode => "оберіть режим підключення (за адресою чи групою)",
        SetupStep::AwaitCity => "введіть або оберіть населений пункт",
        SetupStep::AwaitStreet => "введіть або оберіть вулицю",
        SetupStep::AwaitHouse => "введіть або оберіть номер будинку",
        SetupStep::AwaitAddressConfirmation => "підтвердіть адресу кнопкою нижче",
        SetupStep::AwaitAddressGroupConfirmation => "підтвердіть визначену групу",
        SetupStep::AwaitAddressGroupSelection => "оберіть групу вручну",
        SetupStep::AwaitGroupOnly => "підтвердіть групу для сповіщень",
        SetupStep::AwaitChannel => "оберіть чат/канал або надішліть код підтвердження",
    }
}
