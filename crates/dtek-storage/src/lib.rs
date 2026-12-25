//! SQLite persistence stores with 100% binary and schema compatibility with existing C# databases.

pub mod assistant_context;
pub mod bot_data_api_state;
pub mod bot_state;
pub mod community_forum;
pub mod dotnet_compat;
pub mod dta1;
pub mod error;
pub mod house_outage_notifications;
pub mod interactive_sync_queue;
pub mod post_appearance_launches;
pub mod post_settings;
pub mod queue_alerts;
pub mod resolved_schedules;
pub mod resolved_schedules_read;
pub mod resolved_schedules_retention;
pub mod schedule_delivery_metrics;
pub mod schedule_reminders;
pub mod setup_attempts;
pub mod sqlite;
pub mod subscription_owner;
pub mod telegram_cooldowns;
pub mod template_assistant_quota;
pub mod template_assistant_sessions;
pub mod template_editor_grants;
pub mod webapp_submissions;

pub use assistant_context::{AssistantConversationContextStore, AssistantStoredContext};
pub use bot_data_api_state::{
    BotDataApiStateStore, DataApiChangeCursor, DataApiChangeHint, DataApiChangeJob,
    DataApiChangePage, ObserveReferenceScheduleRequest, ReferenceScheduleNotice,
    ReferenceScheduleNoticeClaim, SaveBindingReadinessRequest,
};
pub use bot_state::{BotStateSaveStatistics, BotStateSqliteStore};
pub use community_forum::{
    CommunityForumConfig, CommunityForumStore, CommunityReleaseAnnouncement,
};
pub use dta1::{EncodedAuditPayload, ResolvedAuditPayload};
pub use error::{StorageError, StorageResult};
pub use house_outage_notifications::{
    house_outage_event_key, HouseOutageNotificationStore, HouseOutageObserveRequest,
};
pub use interactive_sync_queue::{
    InteractiveSyncEnqueueResult, InteractiveSyncJob, InteractiveSyncQueueStore,
};
pub use post_appearance_launches::{
    PostAppearanceLaunchRequest, PostAppearanceWebAppLaunch, PostAppearanceWebAppLaunchStore,
};
pub use post_settings::{
    PostAppearanceSettingsDto, PostSettingsLoadResult, PostSettingsStore,
    SubscriptionCapabilitiesDto, SubscriptionPostSettingsInfo, SubscriptionPreferencesDto,
};
pub use resolved_schedules::ResolvedAddressScheduleSqliteStore;
pub use resolved_schedules_read::{
    CurrentPublicationTarget, ResolvedAddressScheduleReadStore, ResolvedAddressScheduleSnapshot,
};
pub use resolved_schedules_retention::{ResolvedScheduleRetentionBatch, RetentionBatchOptions};
pub use schedule_delivery_metrics::{
    ObserveDeliveryRequest, RecordDeferredDelivery, RecordRecipientOutcome,
    ScheduleDeliveryMetricsStore,
};
pub use schedule_reminders::ScheduleReminderStore;
pub use subscription_owner::TelegramWebAppSubscriptionOwnerStore;
pub use template_assistant_quota::{
    QuotaReservationAttempt, TemplateAssistantQuotaConfig, TemplateAssistantQuotaStore,
    TemplateAssistantReservation, TemplateAssistantUsage,
};
pub use template_assistant_sessions::{
    TemplateAssistantSession, TemplateAssistantSessionIdentity, TemplateAssistantSessionStore,
};
pub use template_editor_grants::{TemplateEditorGrant, TemplateEditorGrantStore};
pub use webapp_submissions::{
    SubmissionLaunchIdentity, TelegramWebAppSubmission, TelegramWebAppSubmissionEnqueueResult,
    TelegramWebAppSubmissionStore,
};
