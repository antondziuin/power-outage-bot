use serde::{Deserialize, Serialize};

/// Result of a Telegram Bot API call (`TelegramApiResult`).
#[derive(Debug, Clone, Default)]
pub struct TelegramApiResult {
    pub success: bool,
    pub is_explicit_rejection: bool,
    pub status_code: Option<u16>,
    pub error_text: Option<String>,
    pub response_body: Option<String>,
    pub message_id: Option<i32>,
}

impl TelegramApiResult {
    pub fn ok(status_code: Option<u16>, message_id: Option<i32>, body: Option<String>) -> Self {
        Self {
            success: true,
            is_explicit_rejection: false,
            status_code,
            error_text: None,
            response_body: body,
            message_id,
        }
    }

    pub fn failed(
        status_code: Option<u16>,
        error: Option<String>,
        body: Option<String>,
        is_explicit_rejection: bool,
    ) -> Self {
        Self {
            success: false,
            is_explicit_rejection,
            status_code,
            error_text: error,
            response_body: body,
            message_id: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TelegramMeInfo {
    pub success: bool,
    pub bot_user_id: Option<i64>,
    pub error_text: Option<String>,
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub struct TelegramChatInfo {
    pub success: bool,
    pub chat_id: Option<String>,
    pub chat_type: Option<String>,
    pub title: Option<String>,
    pub username: Option<String>,
    pub is_forum: Option<bool>,
    pub error_text: Option<String>,
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub struct TelegramChatMemberInfo {
    pub success: bool,
    pub status: Option<String>,
    pub can_manage_topics: Option<bool>,
    pub can_pin_messages: Option<bool>,
    pub can_post_messages: Option<bool>,
    pub error_text: Option<String>,
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub struct TelegramForumTopicInfo {
    pub success: bool,
    pub message_thread_id: Option<i32>,
    pub name: Option<String>,
    pub error_text: Option<String>,
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub struct TelegramChatMemberCountInfo {
    pub success: bool,
    pub member_count: Option<i64>,
    pub error_text: Option<String>,
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramUpdateEnvelope {
    pub ok: bool,
    #[serde(default)]
    pub result: Vec<TelegramUpdateDto>,
}

/// Telegram Update DTO (without `WidgetsBeta` fields per ADR-004).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramUpdateDto {
    pub update_id: i64,
    pub my_chat_member: Option<TelegramChatMemberUpdatedDto>,
    pub message: Option<TelegramMessageDto>,
    pub channel_post: Option<TelegramMessageDto>,
    pub edited_channel_post: Option<TelegramMessageDto>,
    pub callback_query: Option<TelegramCallbackQueryDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramChatMemberUpdatedDto {
    pub chat: Option<TelegramChatDto>,
    pub from: Option<TelegramUserDto>,
    #[serde(default)]
    pub date: i64,
    pub old_chat_member: Option<TelegramChatMemberDto>,
    pub new_chat_member: Option<TelegramChatMemberDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramChatMemberDto {
    pub user: Option<TelegramUserDto>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramCallbackQueryDto {
    pub id: Option<String>,
    pub from: Option<TelegramUserDto>,
    pub message: Option<TelegramMessageDto>,
    pub data: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramMessageDto {
    #[serde(default)]
    pub message_id: i32,
    #[serde(default)]
    pub date: i64,
    pub message_thread_id: Option<i32>,
    pub reply_to_message: Option<Box<TelegramMessageDto>>,
    pub from: Option<TelegramUserDto>,
    pub chat: Option<TelegramChatDto>,
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<TelegramVoiceDto>,
    pub web_app_data: Option<TelegramWebAppDataDto>,
    pub forward_from_chat: Option<TelegramChatDto>,
    pub forward_origin: Option<TelegramMessageOriginDto>,
    pub sender_chat: Option<TelegramChatDto>,
    pub forum_topic_created: Option<TelegramForumTopicCreatedDto>,
    pub forum_topic_edited: Option<TelegramForumTopicEditedDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramVoiceDto {
    pub file_id: String,
    pub duration: i32,
    pub file_size: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramForumTopicCreatedDto {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramForumTopicEditedDto {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramWebAppDataDto {
    pub button_text: Option<String>,
    pub data: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramMessageOriginDto {
    #[serde(rename = "type")]
    pub origin_type: Option<String>,
    pub chat: Option<TelegramChatDto>,
    pub sender_chat: Option<TelegramChatDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramUserDto {
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramChatDto {
    #[serde(default)]
    pub id: i64,
    #[serde(rename = "type")]
    pub chat_type: Option<String>,
    pub title: Option<String>,
    pub username: Option<String>,
    pub is_forum: Option<bool>,
}
