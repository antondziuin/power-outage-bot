//! Central DTEK Data API orchestration: schedule/address adapter, routing, automatic
//! bootstrap, readiness & per-binding cutover, canonical status worker, change feed consumer,
//! reference schedules, and shared address management UI (without WidgetsBeta, ADR-004).

pub mod adapter;
pub mod bootstrap;
pub mod change_feed;
pub mod manage;
pub mod readiness;
pub mod reference;
pub mod routing;
pub mod status_worker;

#[cfg(test)]
mod tests;

pub use adapter::{
    read_setup_address_lines, resolve_target_day_epochs, to_legacy_lookup,
    to_legacy_publication_lookup, to_legacy_region_snapshot, with_address_schedule,
    RegionSnapshotHints, SetupAddressLine,
};
pub use bootstrap::{
    bootstrap_label, capture_initial_snapshot, ensure_first_connection, validate_bootstrap_request,
    validate_bootstrap_snapshot, verify_remote_bootstrap_identity, BootstrapOutcome,
    DataApiInitialSnapshot,
};
pub use change_feed::{
    compute_dispatch_retry_delay, compute_receive_backoff, is_cursor_rewind,
    ChangeFeedDispatchOutcome, ChangeFeedHandlers, ChangeFeedPollOutcome, ChangeFeedRunner,
};
pub use manage::{
    build_shared_manage_card_view, build_shared_manage_list_view, handle_shared_callback,
    is_mapped_shared_publication, is_shared_address_publication, publication_button_hint,
    render_shared_address_card, render_shared_addresses_list, resolve_api_cabinet_web_app_url,
    send_api_cabinet, shared_provider_address_text, try_parse_shared_manage_target,
    IssueConfirmationRequest, SharedAddressConfirmation, SharedCallbackInput,
    SharedCallbackOutcome, SharedCardRequest, SharedListRequest, SharedManageUiState,
};
pub use readiness::{
    classify_readiness_failure, evaluate_publication_readiness, has_only_legacy_source_errors,
    is_fence_region_healthy, run_readiness_loop_tick, try_activate_new_publications,
    DataApiPublicationReadiness, LegacyRegionObservation, ReadinessLoopState, ReadinessTickSummary,
};
pub use reference::{
    build_reference_schedule_notice_text, deliver_reference_schedule_notices,
    has_reference_group_schedule, line_selection_became_ambiguous, observe_reference_address,
    refresh_reference_schedule_notices, refresh_reference_schedule_notices_with_cache,
    selected_line_missing, usable_reference_schedule, ReferenceNoticeDeliverySummary,
    ReferenceNoticeObservationOutcome, ReferenceNoticeScanCache,
};
pub use routing::{
    canonical_bootstrap_api_url, canonical_data_api_url, data_api_address_matches,
    data_api_cutover_binding_matches, data_api_enabled, data_api_failure_text,
    data_api_publication_fingerprint, group_data_api_schedule_batches,
    is_data_api_personal_address, is_data_api_publication_active, needs_binding_readiness,
    resolve_binding_address, resolve_data_api_bot_id, restore_local_connection_state,
    sync_routing_state_to_handle, uses_data_api, DataApiRoutingState, DataApiScheduleBatch,
};
pub use status_worker::{
    compute_status_retry_delay_secs, BotDataApiStatusWorker, StatusWorkerTickParams,
};
