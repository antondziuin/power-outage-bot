pub mod assistant;
pub mod core_catalog;
pub mod submissions;
pub mod subscriptions;
pub mod template_editor;

use std::sync::Arc;

use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, PRAGMA};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use http_body_util::BodyExt;
use serde::Serialize;

use crate::auth::{auth_db_middleware, auth_middleware};
use crate::query_guard::{query_length_guard, raw_query_dos_guard};
use crate::rate_limit::rate_limit_middleware;
use crate::state::WebAppState;
use crate::static_files::serve_static_or_spa;

/// Builds the full `dtek-webapp` Axum router with exact C# middleware ordering and all 23 routes.
pub fn build_router(state: Arc<WebAppState>) -> Router {
    let prefix = state.config.normalized_api_prefix();
    let api = format!("/{prefix}");

    let wwwroot = state.config.wwwroot_dir.clone();
    let prefix_for_fallback = prefix.clone();
    let prefix_for_query = prefix.clone();
    let prefix_for_dos = prefix.clone();
    let limiter = Arc::clone(&state.rate_limiter);
    let state_for_auth = Arc::clone(&state);
    let state_for_auth_db = Arc::clone(&state);

    Router::new()
        // Core / Catalog (8)
        .route("/api-prefix", get(core_catalog::api_prefix))
        .route(&format!("{api}/health"), get(core_catalog::health))
        .route(&format!("{api}/regions"), get(core_catalog::regions))
        .route(&format!("{api}/cities"), get(core_catalog::cities))
        .route(&format!("{api}/streets"), get(core_catalog::streets))
        .route(&format!("{api}/houses"), get(core_catalog::houses))
        .route(
            &format!("{api}/address-group"),
            get(core_catalog::address_group),
        )
        .route(&format!("{api}/groups"), get(core_catalog::groups))
        // Subscription Read & Render (3)
        .route(
            &format!("{api}/schedule-image"),
            get(subscriptions::schedule_image),
        )
        .route(
            &format!("{api}/schedule-last-change"),
            get(subscriptions::schedule_last_change),
        )
        .route(
            &format!("{api}/post-settings"),
            get(subscriptions::post_settings),
        )
        // Inline Submissions (2)
        .route(&format!("{api}/submissions"), post(submissions::submit))
        .route(
            &format!("{api}/submissions/{{launch_id}}"),
            get(submissions::status),
        )
        // Template Editor & Grants (8)
        .route(
            &format!("{api}/template-editor/catalog"),
            get(template_editor::catalog),
        )
        .route(
            &format!("{api}/template-editor/draft"),
            get(template_editor::read_draft),
        )
        .route(
            &format!("{api}/template-editor/download/{{token}}"),
            get(template_editor::download_draft),
        )
        .route(
            &format!("{api}/template-editor-sessions"),
            post(template_editor::create_draft),
        )
        .route(
            &format!("{api}/template-editor/download"),
            post(template_editor::download_post),
        )
        .route(
            &format!("{api}/template-editor/subscription"),
            get(template_editor::read_subscription),
        )
        .route(
            &format!("{api}/template-editor/apply"),
            post(template_editor::apply),
        )
        .route(
            &format!("{api}/template-editor/apply/{{submission_id}}"),
            get(template_editor::apply_status),
        )
        // GPT Template Assistant (2)
        .route(
            &format!("{api}/template-editor/assistant/status"),
            get(assistant::status),
        )
        .route(
            &format!("{api}/template-editor/assistant"),
            post(assistant::generate),
        )
        // Static files from wwwroot/ + SPA fallback to index.html
        .fallback(move |req| {
            let dir = wwwroot.clone();
            let pfx = prefix_for_fallback.clone();
            async move { serve_static_or_spa(dir, pfx, req).await }
        })
        // Each POST handler enforces its own exact streaming byte limit with localized JSON 413.
        .layer(DefaultBodyLimit::disable())
        // Innermost custom middleware: query-string length guard on /{p}/*
        .layer(middleware::from_fn(move |req, next| {
            query_length_guard(prefix_for_query.clone(), req, next)
        }))
        // Post-rate-limit SQLite checks: assistant token session & live subscription ownership
        .layer(middleware::from_fn(move |req, next| {
            auth_db_middleware(Arc::clone(&state_for_auth_db), req, next)
        }))
        // Middle layer (AFTER stateless auth): chained token bucket rate limiter
        .layer(middleware::from_fn(move |req, next| {
            rate_limit_middleware(Arc::clone(&limiter), req, next)
        }))
        // Stateless API auth layer: Telegram HMAC / scope / header format validation
        .layer(middleware::from_fn(move |req, next| {
            auth_middleware(Arc::clone(&state_for_auth), req, next)
        }))
        // Outermost O(1) DoS guard: bounds raw query bytes and pair count before auth
        .layer(middleware::from_fn(move |req, next| {
            raw_query_dos_guard(prefix_for_dos.clone(), req, next)
        }))
        .with_state(state)
}

/// Serializes `value` as JSON with `Content-Type: application/json; charset=utf-8` matching ASP.NET Core 10.
pub(crate) fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = (status, bytes).into_response();
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}

pub(crate) fn json_ok<T: Serialize>(value: &T) -> Response {
    json_response(StatusCode::OK, value)
}

pub(crate) fn apply_no_store_nosniff(headers: &mut HeaderMap) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

pub(crate) fn content_type_media_type(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let media = raw.split(';').next()?.trim();
    if media.is_empty() {
        None
    } else {
        Some(media)
    }
}

pub(crate) fn content_length_exceeds(headers: &HeaderMap, max_bytes: usize) -> bool {
    headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .is_some_and(|len| len > max_bytes as u64)
}

/// Reads an HTTP request body with a strict streaming byte cap (`max_bytes`).
/// Returns `Ok(None)` if the body exceeds `max_bytes`, or `Err(())` on transport read error.
pub(crate) async fn read_bounded_body(
    mut body: Body,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ()> {
    let mut out = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|_| ())?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > max_bytes {
                return Ok(None);
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(Some(out))
}

pub(crate) fn single_header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let values: Vec<_> = headers.get_all(name).iter().collect();
    if values.len() != 1 {
        return None;
    }
    values.first()?.to_str().ok()
}
