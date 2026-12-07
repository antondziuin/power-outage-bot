use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::json;

use crate::backend::AssistantError;
use crate::problem_details::json_error_with_code;
use crate::rate_limit::VerifiedWebAppIdentity;
use crate::routes::{
    apply_no_store_nosniff, content_length_exceeds, content_type_media_type, json_ok,
    json_response, read_bounded_body,
};
use crate::state::WebAppState;
use crate::strict_json::parse_strict_json_object;

const MAXIMUM_REQUEST_BYTES: usize = 384 * 1024;

/// `GET /{p}/template-editor/assistant/status`
pub async fn status(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let user_id = req
        .extensions()
        .get::<VerifiedWebAppIdentity>()
        .map(|id| id.user_id);

    let resp = match state.assistant_backend.status(user_id).await {
        Ok(dto) => json_ok(&dto),
        Err(AssistantError::StorageUnavailable) => storage_error(),
        Err(AssistantError::Api {
            status_code,
            code,
            message,
            usage,
        }) => {
            let status =
                StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_response(
                status,
                &json!({ "error": message, "code": code, "usage": usage }),
            )
        }
    };
    with_no_store_nosniff(resp)
}

/// `POST /{p}/template-editor/assistant`
pub async fn generate(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let Some(identity) = req.extensions().get::<VerifiedWebAppIdentity>().cloned() else {
        return with_no_store_nosniff(json_error_with_code(
            StatusCode::UNAUTHORIZED,
            "Відкрийте редактор із Telegram, щоб скористатися GPT-помічником.",
            "assistant_auth_required",
        ));
    };

    if !content_type_media_type(req.headers())
        .is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"))
    {
        return with_no_store_nosniff(json_error_with_code(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Потрібен JSON-запит.",
            "invalid_request",
        ));
    }

    if content_length_exceeds(req.headers(), MAXIMUM_REQUEST_BYTES) {
        return with_no_store_nosniff(too_large());
    }

    let bytes = match read_bounded_body(req.into_body(), MAXIMUM_REQUEST_BYTES).await {
        Ok(Some(b)) => b,
        Ok(None) => return with_no_store_nosniff(too_large()),
        Err(()) => return with_no_store_nosniff(invalid_request()),
    };

    let map = match parse_strict_json_object(&bytes, 4) {
        Ok(m) => m,
        Err(_) => return with_no_store_nosniff(invalid_request()),
    };

    // Must contain EXACTLY the 3 string keys ("prompt", "html", "scope").
    if map.len() != 3 {
        return with_no_store_nosniff(invalid_request());
    }
    let mut prompt: Option<&str> = None;
    let mut html: Option<&str> = None;
    let mut scope: Option<&str> = None;
    for (k, v) in &map {
        let Some(s) = v.as_str() else {
            return with_no_store_nosniff(invalid_request());
        };
        match k.as_str() {
            "prompt" => prompt = Some(s),
            "html" => html = Some(s),
            "scope" => scope = Some(s),
            _ => return with_no_store_nosniff(invalid_request()),
        }
    }
    let (Some(prompt), Some(html), Some(scope)) = (prompt, html, scope) else {
        return with_no_store_nosniff(invalid_request());
    };

    let resp = match state
        .assistant_backend
        .generate(identity.user_id, prompt, html, scope)
        .await
    {
        Ok(reply) => json_ok(&reply),
        Err(AssistantError::Api {
            status_code,
            code,
            message,
            usage,
        }) => {
            let status =
                StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut resp = json_response(
                status,
                &json!({ "error": message, "code": code, "usage": usage }),
            );
            if status_code == 429 {
                if let Some(ref u) = usage {
                    let delta = (u.resets_at - state.clock.now_utc()).num_seconds().max(1);
                    if let Ok(val) = HeaderValue::from_str(&delta.to_string()) {
                        resp.headers_mut().insert(RETRY_AFTER, val);
                    }
                }
            }
            resp
        }
        Err(AssistantError::StorageUnavailable) => storage_error(),
    };

    with_no_store_nosniff(resp)
}

fn with_no_store_nosniff(mut resp: Response) -> Response {
    apply_no_store_nosniff(resp.headers_mut());
    resp
}

fn storage_error() -> Response {
    json_error_with_code(
        StatusCode::SERVICE_UNAVAILABLE,
        "Облік ліміту GPT тимчасово недоступний. Спробуйте пізніше.",
        "assistant_storage_unavailable",
    )
}

fn too_large() -> Response {
    json_error_with_code(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Запит до GPT завеликий.",
        "request_too_large",
    )
}

fn invalid_request() -> Response {
    json_error_with_code(
        StatusCode::BAD_REQUEST,
        "Не вдалося прочитати запит до GPT.",
        "invalid_request",
    )
}
