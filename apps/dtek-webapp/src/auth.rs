use std::sync::{Arc, LazyLock};

use axum::extract::Request;
use axum::http::header::{CACHE_CONTROL, PRAGMA};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use chrono::Duration;
use dtek_storage::TemplateEditorGrantStore;
use regex::Regex;

use crate::problem_details::{json_error, json_error_with_code};
use crate::query_guard::{has_query_key, single_query_value, strip_api_prefix};
use crate::rate_limit::VerifiedWebAppIdentity;
use crate::state::{VerifiedLaunchIdentity, WebAppState};

pub const INIT_DATA_HEADER: &str = "X-Telegram-Init-Data";
pub const LAUNCH_HEADER: &str = "X-Telegram-Launch";
pub const ASSISTANT_TOKEN_HEADER: &str = "X-Template-Assistant-Token";
pub const DRAFT_TOKEN_HEADER: &str = "X-Template-Editor-Token";
pub const GRANT_HEADER: &str = "X-Template-Editor-Grant";

pub const CATALOG_SCOPE: &str = "catalog";
pub const SUBSCRIPTION_SCOPE: &str = "subscription";
const LAUNCH_LIFETIME_SECONDS: i64 = 15 * 60;

static PUBLIC_APPLY_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: static ASCII regex matching 22-char base64url launchId.
    match Regex::new(r"(?i)\A/template-editor/apply/[A-Za-z0-9_-]{22}/?\z") {
        Ok(re) => re,
        Err(_) => unreachable!("static PUBLIC_APPLY_STATUS_RE failed to compile"),
    }
});

static PUBLIC_DOWNLOAD_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: static ASCII regex matching 43-char base64url draft token.
    match Regex::new(r"(?i)\A/template-editor/download/[A-Za-z0-9_-]{43}/?\z") {
        Ok(re) => re,
        Err(_) => unreachable!("static PUBLIC_DOWNLOAD_TOKEN_RE failed to compile"),
    }
});

/// Extension marker recording whether the request presented a verified `X-Telegram-Init-Data`.
#[derive(Debug, Clone, Copy)]
pub struct VerifiedInitDataFlag(pub bool);

#[derive(Debug, Clone)]
struct PendingAssistantToken(String);

#[derive(Debug, Clone)]
struct PendingOwnerCheck {
    subscription_id: String,
    user_id: i64,
}

/// Returns `true` ONLY for the exact public template-editor operations that bypass Telegram auth
/// (matching `TemplateEditorEndpoints.IsPublicRequest`).
pub fn is_public_template_editor_request(remaining_path: &str, method: &Method) -> bool {
    let trimmed = remaining_path.trim_end_matches('/');
    if *method == Method::GET
        && (trimmed.eq_ignore_ascii_case("/template-editor/catalog")
            || trimmed.eq_ignore_ascii_case("/template-editor/draft")
            || trimmed.eq_ignore_ascii_case("/template-editor/subscription"))
    {
        return true;
    }
    if *method == Method::POST && trimmed.eq_ignore_ascii_case("/template-editor/apply") {
        return true;
    }
    if *method == Method::GET && PUBLIC_APPLY_STATUS_RE.is_match(remaining_path) {
        return true;
    }
    if matches!(*method, Method::GET | Method::HEAD)
        && PUBLIC_DOWNLOAD_TOKEN_RE.is_match(remaining_path)
    {
        return true;
    }
    if *method == Method::POST && trimmed.eq_ignore_ascii_case("/template-editor/download") {
        return true;
    }
    false
}

/// Exact port of `TelegramWebAppAuthentication.UseTelegramWebAppAuthentication`.
pub async fn auth_middleware(
    state: Arc<WebAppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let api_prefix = state.config.normalized_api_prefix();
    let path = request.uri().path().to_string();
    let Some(remaining_slice) = strip_api_prefix(&path, &api_prefix) else {
        return next.run(request).await;
    };
    let remaining = remaining_slice.to_string();

    if remaining.eq_ignore_ascii_case("/health")
        || is_public_template_editor_request(&remaining, request.method())
    {
        return next.run(request).await;
    }

    let trimmed = remaining.trim_end_matches('/');
    let assistant_status = *request.method() == Method::GET
        && trimmed.eq_ignore_ascii_case("/template-editor/assistant/status");
    let assistant_request = assistant_status
        || (*request.method() == Method::POST
            && trimmed.eq_ignore_ascii_case("/template-editor/assistant"));

    if assistant_request {
        let has_assistant_token = request.headers().contains_key(ASSISTANT_TOKEN_HEADER);
        let has_telegram_headers = request.headers().contains_key(INIT_DATA_HEADER)
            || request.headers().contains_key(LAUNCH_HEADER);

        if has_assistant_token {
            let token_owned = {
                let values: Vec<_> = request
                    .headers()
                    .get_all(ASSISTANT_TOKEN_HEADER)
                    .iter()
                    .collect();
                // One credential type at a time avoids silently choosing between two users.
                if values.len() != 1 || has_telegram_headers {
                    return assistant_unauthorized();
                }
                let Some(raw_token) = values
                    .first()
                    .and_then(|v| v.to_str().ok())
                    .filter(|token| TemplateEditorGrantStore::is_well_formed(token))
                else {
                    return assistant_unauthorized();
                };
                raw_token.to_string()
            };
            // Defer SQLite session lookup to `auth_db_middleware` (after `rate_limit_middleware`)
            // so random 43-char token floods are rate-limited in memory before touching SQLite.
            request
                .extensions_mut()
                .insert(PendingAssistantToken(token_owned));
            let mut resp = next.run(request).await;
            ensure_no_store_headers(resp.headers_mut());
            return resp;
        }

        if !has_telegram_headers || !state.config.auth_enabled {
            if assistant_status && !has_telegram_headers {
                let mut resp = next.run(request).await;
                ensure_no_store_headers(resp.headers_mut());
                return resp;
            }
            return assistant_unauthorized();
        }
    }

    if !state.config.auth_enabled {
        return next.run(request).await;
    }

    if !state.token_verifier.has_valid_keys() {
        let mut resp = json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Telegram authorization is unavailable.",
        );
        ensure_no_store_headers(resp.headers_mut());
        return resp;
    }

    let now = state.clock.now_utc();
    let init_headers: Vec<_> = request.headers().get_all(INIT_DATA_HEADER).iter().collect();
    let launch_headers: Vec<_> = request.headers().get_all(LAUNCH_HEADER).iter().collect();
    let has_init_data = !init_headers.is_empty();
    let has_launch = !launch_headers.is_empty();

    if !has_init_data && !has_launch {
        return telegram_unauthorized();
    }

    let mut identity: Option<VerifiedWebAppIdentity> = None;
    if has_init_data {
        if init_headers.len() != 1 {
            return telegram_unauthorized();
        }
        let Some(raw) = init_headers.first().and_then(|v| v.to_str().ok()) else {
            return telegram_unauthorized();
        };
        let Some((user_id, auth_at)) = state.token_verifier.validate_init_data(raw, now) else {
            return telegram_unauthorized();
        };
        identity = Some(VerifiedWebAppIdentity {
            user_id,
            authenticated_at_utc: auth_at,
        });
    }

    let mut launch_identity: Option<VerifiedLaunchIdentity> = None;
    if has_launch {
        if launch_headers.len() != 1 {
            return telegram_unauthorized();
        }
        let Some(raw) = launch_headers.first().and_then(|v| v.to_str().ok()) else {
            return telegram_unauthorized();
        };
        let Some(launch) = state.token_verifier.validate_launch_token(raw, now) else {
            return telegram_unauthorized();
        };
        launch_identity = Some(launch);
    }

    if let (Some(id), Some(launch)) = (&identity, &launch_identity) {
        if id.user_id != launch.user_id {
            return telegram_unauthorized();
        }
    }

    let effective_identity = match identity {
        Some(id) => id,
        None => match &launch_identity {
            Some(launch) => VerifiedWebAppIdentity {
                user_id: launch.user_id,
                authenticated_at_utc: launch.expires_at_utc
                    - Duration::seconds(LAUNCH_LIFETIME_SECONDS),
            },
            None => return telegram_unauthorized(),
        },
    };

    request.extensions_mut().insert(effective_identity.clone());
    request
        .extensions_mut()
        .insert(VerifiedInitDataFlag(has_init_data));
    if let Some(launch) = &launch_identity {
        request.extensions_mut().insert(launch.clone());
    }

    // Inline submissions require BOTH verified Telegram initData AND a bot-issued launch token.
    if is_submission_path(&remaining) && (!has_init_data || launch_identity.is_none()) {
        return telegram_unauthorized();
    }

    let raw_query = request.uri().query();
    if let Some(launch) = &launch_identity {
        if !launch_scope_allows(launch, &remaining, raw_query) {
            return subscription_not_found();
        }
    }

    let needs_owner = requires_subscription_owner(&remaining)
        || (is_submission_path(&remaining)
            && launch_identity
                .as_ref()
                .is_some_and(|l| l.scope == SUBSCRIPTION_SCOPE));

    if needs_owner {
        let sub_id = single_query_value(raw_query, "subscriptionId")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 256);
        let Some(subscription_id) = sub_id else {
            return subscription_not_found();
        };

        // Defer live SQLite `state.db` ownership lookup to `auth_db_middleware` (running AFTER
        // `rate_limit_middleware`) so authenticated request floods are capped in memory first.
        request.extensions_mut().insert(PendingOwnerCheck {
            subscription_id,
            user_id: effective_identity.user_id,
        });
    }

    let mut resp = next.run(request).await;
    ensure_no_store_headers(resp.headers_mut());
    resp
}

/// Inner authentication stage running AFTER `rate_limit_middleware` to execute SQLite-backed
/// assistant capability and live subscription ownership checks only for rate-allowed requests.
pub async fn auth_db_middleware(
    state: Arc<WebAppState>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(PendingAssistantToken(raw_token)) =
        request.extensions_mut().remove::<PendingAssistantToken>()
    {
        let now = state.clock.now_utc();
        match state.assistant_sessions.read(Some(&raw_token), now).await {
            Ok(Some(sess)) => {
                request.extensions_mut().insert(VerifiedWebAppIdentity {
                    user_id: sess.user_id,
                    authenticated_at_utc: sess.created_at,
                });
            }
            Ok(None) => return assistant_unauthorized(),
            Err(_) => {
                let mut resp = json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Авторизація GPT-помічника тимчасово недоступна.",
                );
                ensure_no_store_headers(resp.headers_mut());
                return resp;
            }
        }
    }

    if let Some(PendingOwnerCheck {
        subscription_id,
        user_id,
    }) = request.extensions_mut().remove::<PendingOwnerCheck>()
    {
        let db_path = state.config.state_database_path();
        let is_owner = state
            .owner_store
            .is_owner(&db_path, &subscription_id, user_id)
            .await
            .unwrap_or(false);
        if !is_owner {
            return subscription_not_found();
        }
    }

    next.run(request).await
}

fn is_submission_path(remaining: &str) -> bool {
    let Some(head) = remaining.get(.."/submissions".len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case("/submissions") {
        return false;
    }
    let rest = remaining.get("/submissions".len()..).unwrap_or("");
    rest.is_empty() || rest.starts_with('/')
}

fn requires_subscription_owner(remaining: &str) -> bool {
    let trimmed = remaining.trim_end_matches('/');
    trimmed.eq_ignore_ascii_case("/schedule-image")
        || trimmed.eq_ignore_ascii_case("/schedule-last-change")
        || trimmed.eq_ignore_ascii_case("/post-settings")
        || trimmed.eq_ignore_ascii_case("/template-editor-sessions")
}

fn launch_scope_allows(
    identity: &VerifiedLaunchIdentity,
    remaining: &str,
    raw_query: Option<&str>,
) -> bool {
    if identity.scope == SUBSCRIPTION_SCOPE {
        if !(requires_subscription_owner(remaining) || is_submission_path(remaining)) {
            return false;
        }
        return single_query_value(raw_query, "subscriptionId")
            .is_some_and(|id| id.trim() == identity.subscription_id);
    }

    if identity.scope == CATALOG_SCOPE {
        if is_submission_path(remaining) && !has_query_key(raw_query, "subscriptionId") {
            return true;
        }
        let lower = remaining.trim_end_matches('/').to_ascii_lowercase();
        return matches!(
            lower.as_str(),
            "/regions" | "/cities" | "/streets" | "/houses" | "/address-group" | "/groups"
        );
    }

    false
}

fn ensure_no_store_headers(headers: &mut axum::http::HeaderMap) {
    if !headers.contains_key(CACHE_CONTROL) {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if !headers.contains_key(PRAGMA) {
        headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    }
}

fn telegram_unauthorized() -> Response {
    let mut resp = json_error(
        StatusCode::UNAUTHORIZED,
        "Open this application again from Telegram.",
    );
    ensure_no_store_headers(resp.headers_mut());
    resp
}

fn subscription_not_found() -> Response {
    let mut resp = json_error(StatusCode::NOT_FOUND, "Subscription not found.");
    ensure_no_store_headers(resp.headers_mut());
    resp
}

fn assistant_unauthorized() -> Response {
    let mut resp = json_error_with_code(
        StatusCode::UNAUTHORIZED,
        "Відкрийте редактор із бота, щоб увійти до GPT-помічника.",
        "assistant_auth_required",
    );
    ensure_no_store_headers(resp.headers_mut());
    resp
}
