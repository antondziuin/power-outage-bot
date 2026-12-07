use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{Duration, TimeZone};
use serde_json::json;
use tokio::fs;
use tracing::warn;

use dtek_storage::{PostSettingsLoadResult, ResolvedAddressScheduleSnapshot};

use crate::adapters::CancelOnDrop;
use crate::backend::ImageRenderError;
use crate::problem_details::{json_error, problem_response};
use crate::rate_limit::VerifiedWebAppIdentity;
use crate::routes::core_catalog::first_query_value;
use crate::routes::json_ok;
use crate::schedule_analysis::{
    build_address_label, build_day_schedule_group_info, build_day_schedule_slots,
    format_in_timezone, format_utc_roundtrip, is_selected_day_schedule_unavailable,
    normalize_schedule_json_for_rendering, resolve_response_timezone, sanitize_file_name_part,
    try_analyze_day_schedule_snapshots, try_resolve_day_selector, ScheduleSnapshotRecord,
};
use crate::state::{WebAppRuntimeConfig, WebAppState};
use crate::static_files::apply_strict_no_cache_headers;

const SCHEDULE_SNAPSHOT_HISTORY_DAYS: i64 = 7;

/// `GET /{p}/schedule-image?subscriptionId=&day=`
pub async fn schedule_image(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let sub_id = first_query_value(query, "subscriptionId")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if sub_id.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "subscriptionId is required.");
    }

    let day_param = first_query_value(query, "day");
    let Some(day_selector) = try_resolve_day_selector(day_param.as_deref()) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Invalid day. Use 'today' or 'tomorrow'.",
        );
    };

    let owner_user_id = req
        .extensions()
        .get::<VerifiedWebAppIdentity>()
        .map(|id| id.user_id);

    let state_db = state.config.state_database_path();
    let publication = match state
        .resolved_schedule_store
        .load_current_publication(&state_db, &sub_id, owner_user_id)
        .await
    {
        Ok(Some(target)) => target,
        _ => return json_error(StatusCode::NOT_FOUND, "Subscription not found."),
    };

    let now = state.clock.now_utc();
    let cutoff = now - Duration::days(SCHEDULE_SNAPSHOT_HISTORY_DAYS);
    let candidate_paths = resolve_resolved_schedule_database_candidate_paths(&state.config);
    let loaded =
        load_snapshots_from_candidate_paths(&state, &candidate_paths, &sub_id, cutoff).await;
    let snapshots: Vec<ScheduleSnapshotRecord> = loaded
        .into_iter()
        .filter(|snap| publication.matches(snap))
        .map(to_snapshot_record)
        .collect();

    if snapshots.is_empty() {
        return json_error(
            StatusCode::NOT_FOUND,
            "No schedule snapshots found for provided subscriptionId.",
        );
    }

    let tz = resolve_response_timezone(Some(&state.config.time_zone_id));
    let render_prep = tokio::task::spawn_blocking(move || {
        let analysis = try_analyze_day_schedule_snapshots(&snapshots, day_selector, tz, now)
            .map_err(|err| (false, err))?;
        let source_type = if analysis.last_changed_snapshot.is_some() {
            "last-change"
        } else {
            "latest-observed"
        };
        let Some(source_snapshot) = analysis
            .last_changed_snapshot
            .as_ref()
            .or(analysis.latest_observed_snapshot.as_ref())
        else {
            return Err((
                true,
                "No snapshot source was resolved for selected day.".to_string(),
            ));
        };
        let normalized_json = normalize_schedule_json_for_rendering(
            &source_snapshot.schedule_json,
            &source_snapshot.group_key,
        );
        Ok((
            source_type,
            source_snapshot.group_key.clone(),
            source_snapshot.subscription_id.clone(),
            source_snapshot.captured_at_utc,
            analysis.day_epoch,
            analysis.last_changed_at_utc,
            normalized_json,
        ))
    })
    .await;

    let (
        source_type,
        source_group_key,
        source_subscription_id,
        source_captured_at_utc,
        day_epoch,
        last_changed_at_utc,
        normalized_json,
    ) = match render_prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err((true, msg))) => {
            return problem_response(StatusCode::UNPROCESSABLE_ENTITY, None, msg, None, None);
        }
        Ok(Err((false, err))) => {
            if is_selected_day_schedule_unavailable(&err) {
                return json_error(StatusCode::NOT_FOUND, &err);
            }
            return problem_response(StatusCode::UNPROCESSABLE_ENTITY, None, err, None, None);
        }
        Err(_) => {
            return problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "Failed to analyze schedule snapshots.",
                None,
                None,
            );
        }
    };

    let mut address_label = publication.address_label.clone();
    if address_label.trim().is_empty() {
        let region_name = state.config.region_display_name(&publication.region_id);
        address_label = build_address_label(
            &region_name,
            &publication.city,
            &publication.street,
            &publication.house,
        );
    }
    if address_label.trim().is_empty() {
        address_label = sub_id.clone();
    }

    let png_bytes = match state
        .image_backend
        .render_day_png(
            &normalized_json,
            &source_group_key,
            day_epoch,
            day_selector,
            &address_label,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(ImageRenderError::Busy) => {
            return problem_response(
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                "Schedule rendering is busy. Try again shortly.",
                None,
                Some(5),
            );
        }
        Err(ImageRenderError::Failed(msg)) => {
            warn!(
                subscription_id = %sub_id,
                day = day_selector,
                error = %msg,
                "Failed to render schedule image"
            );
            return problem_response(
                StatusCode::BAD_GATEWAY,
                None,
                "Failed to render schedule image.",
                None,
                None,
            );
        }
    };

    let file_name = format!(
        "schedule-{}-{day_selector}.png",
        sanitize_file_name_part(Some(&sub_id), 64)
    );
    let mut response = (StatusCode::OK, png_bytes).into_response();
    let headers = response.headers_mut();
    apply_strict_no_cache_headers(headers);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
    if let Ok(disp) = HeaderValue::from_str(&format!(
        "attachment; filename={file_name}; filename*=UTF-8''{file_name}"
    )) {
        headers.insert(CONTENT_DISPOSITION, disp);
    }
    if let Ok(v) = HeaderValue::from_str(&source_subscription_id) {
        headers.insert(HeaderName::from_static("x-schedule-subscription-id"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&format_utc_roundtrip(source_captured_at_utc)) {
        headers.insert(HeaderName::from_static("x-schedule-captured-at-utc"), v);
    }
    headers.insert(
        HeaderName::from_static("x-schedule-source-type"),
        HeaderValue::from_static(source_type),
    );
    if let Some(last_changed) = last_changed_at_utc {
        if let Ok(v) = HeaderValue::from_str(&format_utc_roundtrip(last_changed)) {
            headers.insert(HeaderName::from_static("x-schedule-last-changed-at-utc"), v);
        }
    }

    response
}

/// `GET /{p}/schedule-last-change?subscriptionId=&day=`
pub async fn schedule_last_change(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let sub_id = first_query_value(query, "subscriptionId")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if sub_id.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "subscriptionId is required.");
    }

    let day_param = first_query_value(query, "day");
    let Some(day_selector) = try_resolve_day_selector(day_param.as_deref()) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Invalid day. Use 'today' or 'tomorrow'.",
        );
    };

    let owner_user_id = req
        .extensions()
        .get::<VerifiedWebAppIdentity>()
        .map(|id| id.user_id);

    let state_db = state.config.state_database_path();
    let publication = match state
        .resolved_schedule_store
        .load_current_publication(&state_db, &sub_id, owner_user_id)
        .await
    {
        Ok(Some(target)) => target,
        _ => return json_error(StatusCode::NOT_FOUND, "Subscription not found."),
    };

    let now = state.clock.now_utc();
    let cutoff = now - Duration::days(SCHEDULE_SNAPSHOT_HISTORY_DAYS);
    let candidate_paths = resolve_resolved_schedule_database_candidate_paths(&state.config);
    let loaded =
        load_snapshots_from_candidate_paths(&state, &candidate_paths, &sub_id, cutoff).await;
    let snapshots: Vec<ScheduleSnapshotRecord> = loaded
        .into_iter()
        .filter(|snap| publication.matches(snap))
        .map(to_snapshot_record)
        .collect();

    if snapshots.is_empty() {
        return json_error(
            StatusCode::NOT_FOUND,
            "No schedule snapshots found for provided subscriptionId.",
        );
    }

    let snapshots_total = snapshots.len();
    let tz = resolve_response_timezone(Some(&state.config.time_zone_id));
    let analyzed = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let analysis = try_analyze_day_schedule_snapshots(&snapshots, day_selector, tz, now)?;
        let group_info = build_day_schedule_group_info(
            analysis.latest_observed_snapshot.as_ref(),
            analysis.day_epoch,
        );
        let slots = build_day_schedule_slots(
            analysis.latest_observed_snapshot.as_ref(),
            analysis.day_epoch,
        );
        Ok((analysis, group_info, slots))
    })
    .await;

    let (analysis, group_info, slots) = match analyzed {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            if is_selected_day_schedule_unavailable(&err) {
                return json_error(StatusCode::NOT_FOUND, &err);
            }
            return problem_response(StatusCode::UNPROCESSABLE_ENTITY, None, err, None, None);
        }
        Err(_) => {
            return problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "Failed to analyze schedule snapshots.",
                None,
                None,
            );
        }
    };

    let target_day = tz
        .timestamp_opt(analysis.day_epoch, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default();

    json_ok(&json!({
        "subscriptionId": sub_id,
        "day": day_selector,
        "timeZone": tz.name(),
        "targetDayEpoch": analysis.day_epoch,
        "targetDay": target_day,
        "groupKey": group_info.as_ref().map(|g| g.group_key.as_str()),
        "groupLabel": group_info.as_ref().map(|g| g.group_label.as_str()),
        "lastChangedAt": format_in_timezone(analysis.last_changed_at_utc, tz),
        "firstObservedAt": format_in_timezone(analysis.first_observed_at_utc, tz),
        "latestObservedAt": format_in_timezone(analysis.latest_observed_at_utc, tz),
        "lastChangedAtUtc": analysis.last_changed_at_utc.map(format_utc_roundtrip),
        "lastChangedEntryId": analysis.last_changed_entry_id,
        "firstObservedAtUtc": analysis.first_observed_at_utc.map(format_utc_roundtrip),
        "latestObservedAtUtc": analysis.latest_observed_at_utc.map(format_utc_roundtrip),
        "snapshotsTotal": snapshots_total,
        "snapshotsWithSelectedDay": analysis.considered_snapshots,
        "slots": slots,
    }))
}

/// `GET /{p}/post-settings?subscriptionId=`
pub async fn post_settings(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let query = req.uri().query();
    let sub_id = first_query_value(query, "subscriptionId")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if sub_id.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "subscriptionId is required.");
    }

    let state_db = state.config.state_database_path();
    let info = match state.post_settings_store.load(&state_db, &sub_id).await {
        Ok(PostSettingsLoadResult::Success(info)) => info,
        _ => return json_error(StatusCode::NOT_FOUND, "Subscription not found."),
    };

    let group_keys = if info.is_all_groups_subscription {
        let known = state.config.known_region_keys();
        state.region_groups.get(Some(&info.region_id), &known).await
    } else {
        None
    };

    let catalog = state.template_backend.build_preview_catalog(&info).await;
    let unsuitable =
        state
            .template_backend
            .unsuitable_for(&catalog, &info, group_keys.as_ref().map(Vec::len));
    let unsuitable_set: HashSet<&str> = unsuitable.iter().map(String::as_str).collect();

    let image_templates: Vec<_> = catalog
        .into_iter()
        .filter(|preset| {
            !unsuitable_set.contains(preset.id.as_str())
                && !state.template_backend.is_retired(&preset.id, &info)
        })
        .collect();

    json_ok(&json!({
        "subscriptionId": info.subscription_id,
        "addressLabel": info.address_label,
        "groupKey": info.group_key,
        "groupLabel": info.group_label,
        "regionId": info.region_id,
        "isAllGroupsSubscription": info.is_all_groups_subscription,
        "groupKeys": group_keys,
        "unsuitableImageTemplates": unsuitable,
        "settings": info.settings,
        "preferences": info.preferences,
        "capabilities": info.capabilities,
        "destinationLabel": info.destination_label,
        "imageTemplateDefaultCss": state.template_backend.default_css(),
        "imageTemplates": image_templates,
    }))
}

fn to_snapshot_record(s: ResolvedAddressScheduleSnapshot) -> ScheduleSnapshotRecord {
    ScheduleSnapshotRecord {
        entry_id: s.entry_id,
        captured_at_utc: s.captured_at_utc,
        region_id: s.region_id,
        subscription_id: s.subscription_id,
        city: s.city,
        street: s.street,
        house: s.house,
        group_key: s.group_key,
        schedule_json: s.schedule_json,
    }
}

async fn load_snapshots_from_candidate_paths(
    state: &WebAppState,
    candidate_paths: &[PathBuf],
    subscription_id: &str,
    cutoff_utc: chrono::DateTime<chrono::Utc>,
) -> Vec<ResolvedAddressScheduleSnapshot> {
    for path in candidate_paths {
        let exists = fs::try_exists(path).await.unwrap_or(false);
        if !exists {
            continue;
        }

        let mut by_id: BTreeMap<i64, ResolvedAddressScheduleSnapshot> = BTreeMap::new();
        if let Ok(window_rows) = state
            .resolved_schedule_store
            .load_by_subscription(path, subscription_id, Some(cutoff_utc))
            .await
        {
            for row in window_rows {
                by_id.insert(row.entry_id, row);
            }
        }
        let cancel = CancelOnDrop::new();
        if let Ok(baselines) = state
            .resolved_schedule_store
            .load_boundary_baselines(path, subscription_id, cutoff_utc, cancel.token())
            .await
        {
            for row in baselines {
                by_id.entry(row.entry_id).or_insert(row);
            }
        }
        if let Ok(Some(latest)) = state
            .resolved_schedule_store
            .load_latest_by_subscription(path, subscription_id)
            .await
        {
            by_id.entry(latest.entry_id).or_insert(latest);
        }

        if !by_id.is_empty() {
            return by_id.into_values().collect();
        }
    }

    Vec::new()
}

pub(crate) fn resolve_resolved_schedule_database_candidate_paths(
    config: &WebAppRuntimeConfig,
) -> Vec<PathBuf> {
    let configured = config.resolved_schedule_database_path();
    if config.data_api_enabled || config.restrict_history_database_paths {
        return vec![configured];
    }

    let fallback_file_name = configured
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("telegram-channel-outage-bot-resolved-schedules.db")
        .to_string();

    let is_staging = config.environment_name.eq_ignore_ascii_case("Staging");
    let mut candidates = vec![configured];

    let mut roots: Vec<PathBuf> = vec![config.data_directory.clone()];
    if let Ok(env_dir) = std::env::var("TelegramAddressWebApp__DataDirectory") {
        if !env_dir.trim().is_empty() {
            roots.push(PathBuf::from(env_dir.trim()));
        }
    }
    if let Ok(env_dir) = std::env::var("TelegramChannelOutageBot__DataDirectory") {
        if !env_dir.trim().is_empty() {
            roots.push(PathBuf::from(env_dir.trim()));
        }
    }
    #[cfg(windows)]
    if is_staging {
        roots.push(PathBuf::from("data").join("staging"));
    } else {
        roots.push(PathBuf::from("data"));
    }
    #[cfg(not(windows))]
    if is_staging {
        roots.push(PathBuf::from("/var/lib/dtek-staging"));
    } else {
        roots.push(PathBuf::from("/var/lib/dtek"));
    }

    for root in roots {
        candidates.push(root.join(&fallback_file_name));
    }

    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for path in candidates {
        let key = path.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            deduped.push(path);
        }
    }
    deduped
}
