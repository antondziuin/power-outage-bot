//! Schedule publication, fast regional watch, captions, reminders, house outages,
//! interactive sync, delivery metrics, and resolved-schedule retention.

mod cooldown;
pub mod flow;
pub(crate) mod health;
pub mod house_outages;
pub mod interactive_sync;
pub(crate) mod obsolete_groups;
pub mod publish;
pub(crate) mod reference_delay;
pub mod regional;
pub mod reminders;
pub mod retention;
pub mod source_sync;

#[cfg(test)]
mod tests;

pub use flow::{
    append_daily_change_history_entry, append_schedule_change_detail, bind_caption_hash,
    build_caption_frame, build_change_history_summary, build_framed_caption,
    build_group_schedule_summaries_json, build_outage_info_change_notification,
    build_publication_delivery_view, build_publication_png_file_name,
    build_relevant_schedule_for_group_log_json, build_schedule_change_notification,
    compute_published_caption_hash, data_api_address_matches, data_api_region_to_legacy_snapshot,
    data_api_subscription_to_lookup, data_api_subscription_to_publication_lookup,
    delivery_publication_key, delivery_reason_label, delivery_recipient_key, delivery_source_key,
    delivery_stage_label, delivery_status_label, diagnostic_text,
    filter_meaningful_schedule_change_details, find_existing_publication, format_delivery_duration,
    has_schedule_image_template_changed, have_meaningful_group_schedule_changes,
    house_notice_retry_delay, house_outage_target, image_template_operation_group_key,
    interactive_sync_target, is_caption_hash_bound_to, is_data_api_personal_address,
    is_delete_message_result_successful, is_expired_publication_day,
    is_message_level_edit_rejection, is_message_not_modified, is_mykolaiv_schedule_source,
    is_rate_limited, is_schedule_hash_equivalent, is_today_in_timezone, no_outages_operation_key,
    prepend_schedule_update_banner_with_group, prune_daily_change_history, public_address_label,
    publication_button_hint, publication_notice_label, publication_snapshot_fingerprint,
    read_house_outage_observation, read_retry_after, read_schedule_source_update,
    read_schedule_version_stamp, resolve_preferred_schedule_message_id, resolve_schedule_hash,
    resolve_target_day_epochs, sibling_line_publications, supports_dtek_house_outage_notifications,
    supports_schedule_reminders, try_build_schedule_cancellation_notification_text, CaptionRefresh,
    ChangeHistoryInput, FramedCaptionInput, PendingPublishRollback, PublicationDeliveryView,
    PublicationLookupQuery, PublishResult, ScheduleChangeNotificationInput,
    ScheduleSlotsChangeDetail, CAPTION_FRAME_DAY_LABEL, CAPTION_FRAME_UPDATE_BANNER,
};
pub use house_outages::{
    allows_house_outage_notice, process_house_outage_notification, HouseOutageCoordinator,
};
pub use interactive_sync::{
    build_interactive_sync_result_text, queue_interactive_sync, run_interactive_sync_tick,
    InteractiveSyncRequest, INTERACTIVE_SYNC_MAX_RETRIES, TEMPLATE_EDITOR_QUIET_REFRESH_KIND,
    TEMPLATE_EDITOR_SYNC_KIND,
};
pub use publish::{
    append_resolved_schedule_audit, apply_blocked_user_transition, apply_caption_refreshes,
    can_deliver_publication, deliver_missing_chat_owner_notice, handle_telegram_chat_failure,
    paths_match_case_insensitive, pause_missing_subscription_chat,
    publish_all_groups_today_and_tomorrow, publish_today_and_tomorrow,
    regenerate_subscription_day_photos, ChatCooldownTracker, PhotoRegenerationCounts,
    PublishContext, PublishDayOptions, RegionalQuotaHook,
};
pub use regional::{
    collect_address_change_hint_report, publish_address_house_change_hint_unlocked,
    AddressHouseChangeHint, RegionalCandidateOutcome, RegionalPassData, RegionalPassItem,
    RegionalProbeObservation, RegionalProbeState, RegionalPublicationPass,
    RegionalWatchCoordinator, RegularPublicationConfirmation, REGIONAL_CHAT_SENDS_PER_MINUTE,
    REGIONAL_CHAT_SEND_SPACING,
};
pub use reminders::{
    reminder_target_fingerprint, run_schedule_reminder_tick, run_schedule_reminder_tick_with_cache,
    ReminderLoopCache, ScheduleReminderTickOutcome,
};
pub use retention::{
    run_resolved_schedule_retention_tick, ResolvedScheduleRetentionState, RetentionTickOutcome,
    RESOLVED_SCHEDULE_RETENTION_DAYS, RETENTION_MAX_BATCHES_PER_TICK,
};
pub use source_sync::{
    build_source_sync_failure_admin_notification, build_source_sync_recovery_admin_notification,
    flush_source_sync_alerts, is_saved_missing_telegram_chat_error,
    reconcile_missing_subscription_chats, record_subscription_source_failure,
    record_subscription_source_recovery, run_scheduled_sync_tick, set_subscription_source_error,
    sync_subscription_batch, AddressSyncScheduler, ConfirmedRegularPublication,
    ScheduledAddressSyncBatch, SyncBatchReport,
};
