//! Telegram community forum group setup (`/setup_community`) and topic management.
//!
//! Creates and persists 4 structured forum topics in an admin-designated supergroup:
//! - `📢 Оновлення` (closed / read-only for regular users; bot & admins publish release notes)
//! - `🐛 Проблеми` (bug reports & schedule issues)
//! - `💡 Пропозиції` (feature ideas & improvements)
//! - `💬 Спілкування` (general community chat)

use chrono::Utc;
use dtek_core::models::TelegramMessageDto;
use tracing::{info, warn};

use crate::error::BotResult;
use crate::parsing::{sanitize_for_telegram_html, try_parse_command};
use crate::ports::{
    BotPorts, BotRuntimeConfig, CommunityForumConfig, SendLane, SendTextRequest,
};

pub const TOPIC_UPDATES_NAME: &str = "📢 Оновлення";
pub const TOPIC_PROBLEMS_NAME: &str = "🐛 Проблеми";
pub const TOPIC_SUGGESTIONS_NAME: &str = "💡 Пропозиції";
pub const TOPIC_CHAT_NAME: &str = "💬 Спілкування";

// Official Telegram Bot API forum topic icon_color palette values.
const COLOR_UPDATES_BLUE: i32 = 0x6FB9F0;
const COLOR_PROBLEMS_CORAL: i32 = 0xFB6F5F;
const COLOR_SUGGESTIONS_GOLD: i32 = 0xFFD67E;
const COLOR_CHAT_GREEN: i32 = 0x8EEE98;

const WELCOME_UPDATES_HTML: &str = "📢 <b>Оновлення бота та сервісу</b>\n\n\
У цій гілці автоматично публікуються новини про нові функції, покращення та виправлення бота і сервісу графіків.\n\n\
🔒 Гілка відкрита лише для читання, щоб важливі оновлення не губилися серед обговорень. Обговорити зміни можна у гілці «💬 Спілкування».";

const WELCOME_PROBLEMS_HTML: &str = "🐛 <b>Повідомлення про проблеми</b>\n\n\
Знайшли помилку в роботі бота або неточність у графіку? Опишіть проблему тут.\n\n\
<b>Щоб ми швидше допомогли, вкажіть:</b>\n\
• область та населений пункт (або чергу);\n\
• що саме сталося і що ви очікували побачити;\n\
• за можливості — скриншот повідомлення від бота.";

const WELCOME_SUGGESTIONS_HTML: &str = "💡 <b>Пропозиції та ідеї</b>\n\n\
Маєте ідею, як зробити бота зручнішим або яку нову функцію додати? Пишіть сюди!\n\n\
Найкорисніші пропозиції будемо брати в роботу й публікувати про них у гілці «📢 Оновлення».";

const WELCOME_CHAT_HTML: &str = "💬 <b>Загальне спілкування</b>\n\n\
Тут можна спілкуватися про роботу бота, ділитися досвідом налаштування каналів і сповіщень та обговорювати ситуацію з відключеннями.\n\n\
🤝 Будь ласка, поважайте одне одного та дотримуйтеся тематики гілок.";

/// Handles `/setup_community` inside a non-private chat (group/supergroup).
/// Returns `Ok(true)` if the message matched `/setup_community` (even when silently ignored for non-admins).
pub async fn try_handle_group_community_command(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    message: &TelegramMessageDto,
    bot_id: i64,
) -> BotResult<bool> {
    let raw_text = message.text.as_deref().unwrap_or("").trim();
    let Some((cmd, args)) = try_parse_command(raw_text) else {
        return Ok(false);
    };
    if cmd != "/setup_community" {
        return Ok(false);
    }

    let Some(chat) = &message.chat else {
        return Ok(true);
    };
    let user_id = message.from.as_ref().map_or(0, |u| u.id);
    if !config.is_admin(user_id) {
        // Silently ignore non-admin invocations in any group to avoid spam or info leaks.
        return Ok(true);
    }

    let chat_id_str = chat.id.to_string();
    let reply_thread_id = message.message_thread_id;
    let bot_token = &config.bot.bot_token;

    // 1. Verify the target chat is a forum-enabled supergroup.
    let chat_info = ports.telegram.get_chat(bot_token, &chat_id_str).await?;
    let effective_chat_type = chat_info
        .chat_type
        .as_deref()
        .or(chat.chat_type.as_deref())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_forum = chat_info
        .is_forum
        .or(chat.is_forum)
        .unwrap_or(false);

    if !chat_info.success || effective_chat_type != "supergroup" || !is_forum {
        let guide = "⚠️ <b>У цій групі ще не увімкнено Теми (Форум).</b>\n\n\
Щоб бот зміг створити гілки:\n\
1. Відкрийте налаштування групи → увімкніть <b>Теми (Topics)</b>.\n\
2. Додайте бота в адміністратори з правами:\n\
   • <b>Керування темами (Manage Topics)</b>\n\
   • <b>Закріплення повідомлень (Pin Messages)</b>\n\
3. Виконайте <code>/setup_community</code> у групі ще раз.";
        send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, guide).await?;
        return Ok(true);
    }

    // 2. Verify bot is administrator with `can_manage_topics`.
    let effective_bot_id = if bot_id > 0 {
        bot_id
    } else {
        ports
            .telegram
            .get_me(bot_token)
            .await?
            .bot_user_id
            .unwrap_or(0)
    };
    if effective_bot_id <= 0 {
        send_group_reply(
            ports,
            bot_token,
            &chat_id_str,
            reply_thread_id,
            "❌ Не вдалося визначити ID бота для перевірки прав адміністратора.",
        )
        .await?;
        return Ok(true);
    }

    let member = ports
        .telegram
        .get_chat_member(bot_token, &chat_id_str, effective_bot_id)
        .await?;
    let status = member
        .status
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_creator = status == "creator";
    let can_manage_topics = is_creator
        || (status == "administrator" && member.can_manage_topics == Some(true));
    let can_pin_messages = is_creator
        || (status == "administrator" && member.can_pin_messages != Some(false));

    if !member.success || !can_manage_topics {
        let msg = "⚠️ <b>Боту бракує прав адміністратора.</b>\n\n\
Надайте боту в цій групі права:\n\
• <b>Керування темами (Manage Topics)</b> — обов'язково для створення гілок та закриття гілки «📢 Оновлення»;\n\
• <b>Закріплення повідомлень (Pin Messages)</b> — щоб закріпити правила в кожній гілці.\n\n\
Після цього повторіть <code>/setup_community</code>.";
        send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, msg).await?;
        return Ok(true);
    }

    // 3. Idempotency check unless explicit `reset` / `recreate` argument is passed.
    let force_reset = matches!(
        args.trim().to_ascii_lowercase().as_str(),
        "reset" | "recreate" | "force"
    );
    let db_path = config.state_db_path();
    if !force_reset {
        if let Some(existing) = ports.ops_store.load_community_forum_config(&db_path).await? {
            if existing.chat_id == chat_id_str {
                let already_msg = format!(
                    "ℹ️ <b>Група спільноти вже налаштована.</b>\n\n\
• {TOPIC_UPDATES_NAME}: thread <code>{}</code>\n\
• {TOPIC_PROBLEMS_NAME}: thread <code>{}</code>\n\
• {TOPIC_SUGGESTIONS_NAME}: thread <code>{}</code>\n\
• {TOPIC_CHAT_NAME}: thread <code>{}</code>\n\n\
Якщо потрібно створити гілки заново, виконайте <code>/setup_community reset</code>.",
                    existing.updates_thread_id,
                    existing.problems_thread_id,
                    existing.suggestions_thread_id,
                    existing.chat_thread_id
                );
                send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, &already_msg)
                    .await?;
                return Ok(true);
            }
        }
    }

    // 4. Create the 4 topics, post & pin starter messages, and close the Updates topic.
    let updates_thread_id = match create_and_initialize_topic(
        ports,
        bot_token,
        &chat_id_str,
        TOPIC_UPDATES_NAME,
        COLOR_UPDATES_BLUE,
        WELCOME_UPDATES_HTML,
        can_pin_messages,
        true,
    )
    .await?
    {
        Ok(id) => id,
        Err(err_text) => {
            send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, &err_text).await?;
            return Ok(true);
        }
    };

    let problems_thread_id = match create_and_initialize_topic(
        ports,
        bot_token,
        &chat_id_str,
        TOPIC_PROBLEMS_NAME,
        COLOR_PROBLEMS_CORAL,
        WELCOME_PROBLEMS_HTML,
        can_pin_messages,
        false,
    )
    .await?
    {
        Ok(id) => id,
        Err(err_text) => {
            send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, &err_text).await?;
            return Ok(true);
        }
    };

    let suggestions_thread_id = match create_and_initialize_topic(
        ports,
        bot_token,
        &chat_id_str,
        TOPIC_SUGGESTIONS_NAME,
        COLOR_SUGGESTIONS_GOLD,
        WELCOME_SUGGESTIONS_HTML,
        can_pin_messages,
        false,
    )
    .await?
    {
        Ok(id) => id,
        Err(err_text) => {
            send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, &err_text).await?;
            return Ok(true);
        }
    };

    let chat_thread_id = match create_and_initialize_topic(
        ports,
        bot_token,
        &chat_id_str,
        TOPIC_CHAT_NAME,
        COLOR_CHAT_GREEN,
        WELCOME_CHAT_HTML,
        can_pin_messages,
        false,
    )
    .await?
    {
        Ok(id) => id,
        Err(err_text) => {
            send_group_reply(ports, bot_token, &chat_id_str, reply_thread_id, &err_text).await?;
            return Ok(true);
        }
    };

    // 5. Persist community forum binding in SQLite.
    let title = chat_info.title.or_else(|| chat.title.clone());
    let saved_config = CommunityForumConfig {
        chat_id: chat_id_str.clone(),
        chat_title: title.clone(),
        updates_thread_id,
        problems_thread_id,
        suggestions_thread_id,
        chat_thread_id,
        configured_by_user_id: user_id,
        updated_at_utc: Utc::now(),
    };
    ports
        .ops_store
        .save_community_forum_config(&db_path, &saved_config)
        .await?;

    // 6. Close and hide the default General topic so only the 4 curated topics remain visible.
    let mut general_hidden = false;
    match ports
        .telegram
        .close_general_forum_topic(bot_token, &chat_id_str, SendLane::Interactive)
        .await
    {
        Ok(res) if !res.success => {
            let desc = res.error_text.as_deref().unwrap_or("");
            if !desc.to_ascii_lowercase().contains("topic_not_modified") {
                warn!(chat_id = %chat_id_str, error = desc, "Failed to close General topic (continuing).");
            }
        }
        Err(err) => {
            warn!(chat_id = %chat_id_str, error = %err, "Error closing General topic (continuing).");
        }
        _ => {}
    }
    match ports
        .telegram
        .hide_general_forum_topic(bot_token, &chat_id_str, SendLane::Interactive)
        .await
    {
        Ok(res) if res.success => {
            general_hidden = true;
        }
        Ok(res) => {
            let desc = res.error_text.as_deref().unwrap_or("");
            if desc.to_ascii_lowercase().contains("topic_not_modified") {
                general_hidden = true;
            } else {
                warn!(chat_id = %chat_id_str, error = desc, "Failed to hide General topic (continuing).");
            }
        }
        Err(err) => {
            warn!(chat_id = %chat_id_str, error = %err, "Error hiding General topic (continuing).");
        }
    }

    info!(
        chat_id = %chat_id_str,
        updates_thread_id,
        problems_thread_id,
        suggestions_thread_id,
        chat_thread_id,
        general_hidden,
        configured_by_user_id = user_id,
        "Community forum topics created and persisted."
    );

    let pin_note = if can_pin_messages {
        "Вітальні повідомлення закріплені в кожній гілці."
    } else {
        "ℹ️ Щоб бот міг закріплювати повідомлення, надайте право «Закріплення повідомлень»."
    };
    let general_note = if general_hidden {
        "\nТопік «General» автоматично закрито й приховано."
    } else {
        ""
    };

    let done_msg = format!(
        "✅ <b>Групу спільноти налаштовано!</b>\n\n\
Створено гілки:\n\
• {TOPIC_UPDATES_NAME} — 🔒 закрита для звичайних учасників (автоматичні оновлення після релізів)\n\
• {TOPIC_PROBLEMS_NAME} — для повідомлень про баги та неточності\n\
• {TOPIC_SUGGESTIONS_NAME} — для ідей та побажань\n\
• {TOPIC_CHAT_NAME} — для обговорень\n\n\
{pin_note}{general_note}\n\
Нові релізи бота та сервісу графіків автоматично публікуватимуться у гілку «{TOPIC_UPDATES_NAME}»."
    );
    // Send confirmation to the admin's private chat so we don't post into hidden General;
    // fall back to the chat topic if the admin hasn't opened DM with the bot.
    let dm_res = ports
        .telegram
        .send_text(
            bot_token,
            SendTextRequest {
                chat_id: user_id.to_string(),
                text: done_msg.clone(),
                lane: SendLane::Interactive,
                ..SendTextRequest::default()
            },
        )
        .await;
    if !dm_res.as_ref().is_ok_and(|r| r.success) {
        let fallback_thread = if general_hidden {
            Some(chat_thread_id)
        } else {
            reply_thread_id
        };
        send_group_reply(ports, bot_token, &chat_id_str, fallback_thread, &done_msg).await?;
    }
    Ok(true)
}

/// Handles `/setup_community` in a private chat for admins (shows status + instructions).
pub async fn handle_private_community_command(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    user_id: i64,
) -> BotResult<bool> {
    if !config.is_admin(user_id) {
        return Ok(false);
    }

    let db_path = config.state_db_path();
    let current = ports.ops_store.load_community_forum_config(&db_path).await?;
    let status_block = if let Some(cfg) = current {
        let title = cfg
            .chat_title
            .as_deref()
            .map(sanitize_for_telegram_html)
            .unwrap_or_else(|| "Без назви".to_owned());
        format!(
            "<b>Поточна прив'язана група:</b>\n\
• Назва: <b>{title}</b>\n\
• Chat ID: <code>{}</code>\n\
• {TOPIC_UPDATES_NAME}: <code>{}</code>\n\
• {TOPIC_PROBLEMS_NAME}: <code>{}</code>\n\
• {TOPIC_SUGGESTIONS_NAME}: <code>{}</code>\n\
• {TOPIC_CHAT_NAME}: <code>{}</code>\n\n",
            sanitize_for_telegram_html(&cfg.chat_id),
            cfg.updates_thread_id,
            cfg.problems_thread_id,
            cfg.suggestions_thread_id,
            cfg.chat_thread_id
        )
    } else {
        "<b>Поточний статус:</b> група спільноти ще не налаштована.\n\n".to_owned()
    };

    let text = format!(
        "👥 <b>Налаштування групи спільноти</b>\n\n\
{status_block}\
<b>Як налаштувати (або переприв'язати) групу:</b>\n\
1. Створіть групу в Telegram та увімкніть у її налаштуваннях <b>Теми (Topics)</b>.\n\
2. Додайте цього бота до групи та призначте адміністратором з правами:\n\
   • <b>Керування темами (Manage Topics)</b>\n\
   • <b>Закріплення повідомлень (Pin Messages)</b>\n\
3. Надішліть команду <code>/setup_community</code> прямо в групі.\n\n\
Бот автоматично створить 4 гілки, закріпить правила, закриє «{TOPIC_UPDATES_NAME}» від сторонніх повідомлень і підключить автопублікацію релізів."
    );

    let _ = ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.to_string(),
                text,
                lane: SendLane::Interactive,
                ..SendTextRequest::default()
            },
        )
        .await?;
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal topic creation helper passing Telegram parameters explicitly"
)]
async fn create_and_initialize_topic(
    ports: &BotPorts,
    bot_token: &str,
    chat_id: &str,
    name: &str,
    icon_color: i32,
    welcome_html: &str,
    can_pin: bool,
    close_after_welcome: bool,
) -> BotResult<Result<i32, String>> {
    let created = match ports
        .telegram
        .create_forum_topic(
            bot_token,
            chat_id,
            name,
            Some(icon_color),
            SendLane::Interactive,
        )
        .await
    {
        Ok(res) => res,
        Err(err) if err.is_cancelled() => return Err(err),
        Err(err) => {
            return Ok(Err(format!(
                "❌ Помилка створення гілки «{}»: <code>{}</code>",
                sanitize_for_telegram_html(name),
                sanitize_for_telegram_html(&err.to_string())
            )));
        }
    };

    let Some(thread_id) = created.message_thread_id.filter(|id| *id > 0) else {
        let reason = created
            .error_text
            .unwrap_or_else(|| "невідома помилка Telegram API".to_owned());
        return Ok(Err(format!(
            "❌ Не вдалося створити гілку «{}»: <code>{}</code>",
            sanitize_for_telegram_html(name),
            sanitize_for_telegram_html(&reason)
        )));
    };

    let welcome_res = ports
        .telegram
        .send_text(
            bot_token,
            SendTextRequest {
                chat_id: chat_id.to_owned(),
                text: welcome_html.to_owned(),
                lane: SendLane::Interactive,
                message_thread_id: Some(thread_id),
                disable_notification: true,
                ..SendTextRequest::default()
            },
        )
        .await;

    match welcome_res {
        Ok(res) if res.success => {
            if can_pin {
                if let Some(msg_id) = res.message_id {
                    let pin_res = ports
                        .telegram
                        .pin_chat_message(bot_token, chat_id, msg_id, true, SendLane::Interactive)
                        .await;
                    if let Ok(r) = pin_res {
                        if !r.success {
                            warn!(
                                chat_id,
                                thread_id,
                                error = ?r.error_text,
                                "Failed to pin community welcome message (continuing)."
                            );
                        }
                    }
                }
            }
        }
        Ok(res) => {
            warn!(
                chat_id,
                thread_id,
                error = ?res.error_text,
                "Failed to post community welcome message (continuing)."
            );
        }
        Err(err) => {
            warn!(
                chat_id,
                thread_id,
                error = %err,
                "Error posting community welcome message (continuing)."
            );
        }
    }

    if close_after_welcome {
        let close_res = match ports
            .telegram
            .close_forum_topic(bot_token, chat_id, thread_id, SendLane::Interactive)
            .await
        {
            Ok(res) => res,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                return Ok(Err(format!(
                    "❌ Не вдалося закрити гілку «{}»: <code>{}</code>",
                    sanitize_for_telegram_html(name),
                    sanitize_for_telegram_html(&err.to_string())
                )));
            }
        };
        if !close_res.success {
            let reason = close_res
                .error_text
                .unwrap_or_else(|| "невідома помилка Telegram API".to_owned());
            return Ok(Err(format!(
                "⚠️ Гілку «{}» створено, але не вдалося закрити для звичайних учасників: <code>{}</code>",
                sanitize_for_telegram_html(name),
                sanitize_for_telegram_html(&reason)
            )));
        }
    }

    Ok(Ok(thread_id))
}

async fn send_group_reply(
    ports: &BotPorts,
    bot_token: &str,
    chat_id: &str,
    message_thread_id: Option<i32>,
    text: &str,
) -> BotResult<()> {
    let _ = ports
        .telegram
        .send_text(
            bot_token,
            SendTextRequest {
                chat_id: chat_id.to_owned(),
                text: text.to_owned(),
                lane: SendLane::Interactive,
                message_thread_id,
                disable_notification: false,
                ..SendTextRequest::default()
            },
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_doubles::{MockBotHarness, RecordedTelegramCall};
    use dtek_core::models::{
        TelegramChatDto, TelegramChatInfo, TelegramChatMemberInfo, TelegramUserDto,
    };

    fn admin_config() -> BotRuntimeConfig {
        let mut config = BotRuntimeConfig::default();
        config.bot.enabled = true;
        config.bot.bot_token = "123456:TEST_TOKEN".to_owned();
        config.bot.admin_user_ids = vec![777];
        config
    }

    fn group_command_message(chat_id: i64, user_id: i64, text: &str, is_forum: bool) -> TelegramMessageDto {
        TelegramMessageDto {
            message_id: 50,
            chat: Some(TelegramChatDto {
                id: chat_id,
                chat_type: Some("supergroup".to_owned()),
                title: Some("Спільнота Світло".to_owned()),
                is_forum: Some(is_forum),
                ..TelegramChatDto::default()
            }),
            from: Some(TelegramUserDto {
                id: user_id,
                first_name: Some("Admin".to_owned()),
                ..TelegramUserDto::default()
            }),
            text: Some(text.to_owned()),
            ..TelegramMessageDto::default()
        }
    }

    #[tokio::test]
    async fn ignores_non_admin_setup_community_silently() -> BotResult<()> {
        let harness = MockBotHarness::new();
        let config = admin_config();
        let msg = group_command_message(-100999888, 12345, "/setup_community", true);

        let handled =
            try_handle_group_community_command(&harness.ports(), &config, &msg, 999_001).await?;
        assert!(handled);
        assert!(harness.telegram.recorded_calls().is_empty());
        assert!(harness.ops_store.community_forum_config.lock().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_non_forum_group_with_instructions() -> BotResult<()> {
        let harness = MockBotHarness::new();
        let config = admin_config();
        let chat_id = "-100999888".to_owned();
        harness.telegram.chats.lock().insert(
            chat_id.clone(),
            TelegramChatInfo {
                success: true,
                chat_id: Some(chat_id),
                chat_type: Some("supergroup".to_owned()),
                title: Some("Test Group".to_owned()),
                is_forum: Some(false),
                ..TelegramChatInfo::default()
            },
        );

        let msg = group_command_message(-100999888, 777, "/setup_community", false);
        let handled =
            try_handle_group_community_command(&harness.ports(), &config, &msg, 999_001).await?;
        assert!(handled);

        let calls = harness.telegram.recorded_calls();
        assert_eq!(calls.len(), 1);
        match &calls[0] {
            RecordedTelegramCall::SendText { text, .. } => {
                assert!(text.contains("Теми (Форум)"));
            }
            other => panic!("unexpected call: {other:?}"),
        }
        assert!(harness.ops_store.community_forum_config.lock().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_bot_without_manage_topics_permission() -> BotResult<()> {
        let harness = MockBotHarness::new();
        let config = admin_config();
        let chat_id = "-100999888".to_owned();
        harness.telegram.chats.lock().insert(
            chat_id.clone(),
            TelegramChatInfo {
                success: true,
                chat_id: Some(chat_id.clone()),
                chat_type: Some("supergroup".to_owned()),
                title: Some("Forum Group".to_owned()),
                is_forum: Some(true),
                ..TelegramChatInfo::default()
            },
        );
        harness.telegram.chat_members.lock().insert(
            (chat_id, 999_001),
            TelegramChatMemberInfo {
                success: true,
                status: Some("administrator".to_owned()),
                can_manage_topics: Some(false),
                can_pin_messages: Some(true),
                ..TelegramChatMemberInfo::default()
            },
        );

        let msg = group_command_message(-100999888, 777, "/setup_community", true);
        let handled =
            try_handle_group_community_command(&harness.ports(), &config, &msg, 999_001).await?;
        assert!(handled);
        assert!(harness.ops_store.community_forum_config.lock().is_none());
        let calls = harness.telegram.recorded_calls();
        assert_eq!(calls.len(), 1);
        match &calls[0] {
            RecordedTelegramCall::SendText { text, .. } => {
                assert!(text.contains("Керування темами"));
            }
            other => panic!("unexpected call: {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn creates_four_topics_pins_welcomes_closes_updates_and_is_idempotent() -> BotResult<()> {
        let harness = MockBotHarness::new();
        let config = admin_config();
        let chat_id = "-1001234567890".to_owned();
        harness.telegram.chats.lock().insert(
            chat_id.clone(),
            TelegramChatInfo {
                success: true,
                chat_id: Some(chat_id.clone()),
                chat_type: Some("supergroup".to_owned()),
                title: Some("Спільнота Світло".to_owned()),
                is_forum: Some(true),
                ..TelegramChatInfo::default()
            },
        );

        let msg = group_command_message(-1001234567890, 777, "/setup_community@my_bot", true);
        let handled =
            try_handle_group_community_command(&harness.ports(), &config, &msg, 999_001).await?;
        assert!(handled);

        let saved = harness
            .ops_store
            .community_forum_config
            .lock()
            .clone()
            .expect("community config saved");
        assert_eq!(saved.chat_id, chat_id);
        assert_eq!(saved.updates_thread_id, 10);
        assert_eq!(saved.problems_thread_id, 11);
        assert_eq!(saved.suggestions_thread_id, 12);
        assert_eq!(saved.chat_thread_id, 13);

        let calls = harness.telegram.recorded_calls();
        let created_names: Vec<&str> = calls
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::CreateForumTopic { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            created_names,
            vec![
                TOPIC_UPDATES_NAME,
                TOPIC_PROBLEMS_NAME,
                TOPIC_SUGGESTIONS_NAME,
                TOPIC_CHAT_NAME
            ]
        );

        let closed_threads: Vec<i32> = calls
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::CloseForumTopic {
                    message_thread_id, ..
                } => Some(*message_thread_id),
                _ => None,
            })
            .collect();
        assert_eq!(closed_threads, vec![10]);

        let pinned_count = calls
            .iter()
            .filter(|c| matches!(c, RecordedTelegramCall::PinChatMessage { .. }))
            .count();
        assert_eq!(pinned_count, 4);

        assert!(calls.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::CloseGeneralForumTopic { chat_id: cid } if cid == &chat_id
        )));
        assert!(calls.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::HideGeneralForumTopic { chat_id: cid } if cid == &chat_id
        )));

        // Re-running without `reset` does not duplicate topics.
        harness.telegram.calls.lock().clear();
        try_handle_group_community_command(&harness.ports(), &config, &msg, 999_001).await?;
        let second_calls = harness.telegram.recorded_calls();
        assert!(
            !second_calls
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::CreateForumTopic { .. })),
            "re-running /setup_community must be idempotent"
        );
        Ok(())
    }
}
