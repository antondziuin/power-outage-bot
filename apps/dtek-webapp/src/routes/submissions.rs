use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::{CACHE_CONTROL, RETRY_AFTER};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use indexmap::IndexMap;
use serde_json::{json, Value};

use dtek_storage::{
    SubmissionLaunchIdentity, TelegramWebAppSubmission, TelegramWebAppSubmissionEnqueueResult,
    TelegramWebAppSubmissionStore,
};

use crate::auth::{VerifiedInitDataFlag, CATALOG_SCOPE, LAUNCH_HEADER, SUBSCRIPTION_SCOPE};
use crate::problem_details::{json_error, json_error_with_code};
use crate::rate_limit::VerifiedWebAppIdentity;
use crate::routes::{
    content_length_exceeds, content_type_media_type, json_response, read_bounded_body,
    single_header_str,
};
use crate::state::{VerifiedLaunchIdentity, WebAppState};
use crate::strict_json::parse_strict_json_object;

const STATUS_PENDING: &str = "pending";
const STATUS_COMPLETED: &str = "completed";
const STATUS_REJECTED: &str = "rejected";

/// `POST /{p}/submissions`
pub async fn submit(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let launch_identity = req.extensions().get::<VerifiedLaunchIdentity>().cloned();
    let verified_init = req
        .extensions()
        .get::<VerifiedInitDataFlag>()
        .copied()
        .is_some_and(|f| f.0);
    let user_identity = req.extensions().get::<VerifiedWebAppIdentity>().cloned();

    let Some(identity) = authorized_launch(launch_identity, verified_init, user_identity.as_ref())
    else {
        return unauthorized();
    };

    let content_type = content_type_media_type(req.headers());
    if !content_type.is_some_and(|ct| ct.eq_ignore_ascii_case("application/json")) {
        return with_no_store(json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Потрібні дані JSON.",
        ));
    }

    let max_payload_bytes = TelegramWebAppSubmissionStore::payload_limit_for_scope(&identity.scope);
    if content_length_exceeds(req.headers(), max_payload_bytes) {
        return with_no_store(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Завеликий запит.",
        ));
    }

    let launch_header_value = single_header_str(req.headers(), LAUNCH_HEADER)
        .unwrap_or("")
        .to_string();

    let body_bytes = match read_bounded_body(req.into_body(), max_payload_bytes).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return with_no_store(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Завеликий запит.",
            ));
        }
        Err(()) => {
            return with_no_store(json_error(
                StatusCode::BAD_REQUEST,
                "Не вдалося прочитати дані форми.",
            ));
        }
    };

    let root = match parse_strict_json_object(&body_bytes, 12) {
        Ok(map) => map,
        Err(_) => {
            return with_no_store(json_error(
                StatusCode::BAD_REQUEST,
                "Не вдалося прочитати дані форми.",
            ));
        }
    };

    if !is_valid_payload(&root, &identity, &launch_header_value) {
        return with_no_store(json_error(
            StatusCode::BAD_REQUEST,
            "Форма вже неактуальна або дані неповні. Відкрийте її з бота ще раз.",
        ));
    }

    if let Err(err_msg) = validate_image_template(&root, &identity, &state).await {
        return with_no_store(json_error_with_code(
            StatusCode::BAD_REQUEST,
            &err_msg,
            "invalid_template",
        ));
    }

    let now = state.clock.now_utc();
    if identity.expires_at_utc <= now {
        return unauthorized();
    }

    let payload_text = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            return with_no_store(json_error(
                StatusCode::BAD_REQUEST,
                "Не вдалося прочитати дані форми.",
            ));
        }
    };

    let db_path =
        match TelegramWebAppSubmissionStore::resolve_database_path(&state.config.data_directory) {
            Ok(p) => p,
            Err(_) => {
                return with_no_store(json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Не вдалося передати дані боту. Спробуйте ще раз.",
                ));
            }
        };

    let store_identity = SubmissionLaunchIdentity {
        user_id: identity.user_id,
        launch_id: identity.launch_id.clone(),
        scope: identity.scope.clone(),
        subscription_id: identity.subscription_id.clone(),
        expires_at_utc: identity.expires_at_utc,
    };

    let outcome =
        match TelegramWebAppSubmissionStore::enqueue(&db_path, store_identity, payload_text, now)
            .await
        {
            Ok(res) => res,
            Err(_) => {
                // Do not reveal configuration paths, launch capabilities, SQL, or submitted settings.
                return with_no_store(json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Не вдалося передати дані боту. Спробуйте ще раз.",
                ));
            }
        };

    match outcome {
        TelegramWebAppSubmissionEnqueueResult::Conflict => {
            return with_no_store(json_error(
                StatusCode::CONFLICT,
                "Ця форма вже надіслана. Відкрийте нову форму, щоб змінити вибір.",
            ));
        }
        TelegramWebAppSubmissionEnqueueResult::Busy => {
            let mut resp = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Попередній вибір ще обробляється. Спробуйте за кілька секунд.",
            );
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("5"));
            return with_no_store(resp);
        }
        TelegramWebAppSubmissionEnqueueResult::Accepted
        | TelegramWebAppSubmissionEnqueueResult::AlreadyAccepted => {}
    }

    let submission = match TelegramWebAppSubmissionStore::get(
        &db_path,
        identity.user_id,
        &identity.launch_id,
        state.clock.now_utc(),
    )
    .await
    {
        Ok(Some(sub)) => sub,
        _ => {
            return with_no_store(json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Не вдалося передати дані боту. Спробуйте ще раз.",
            ));
        }
    };

    let code = if submission.status == STATUS_PENDING {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    with_no_store(submission_response(&submission, code))
}

/// `GET /{p}/submissions/{launchId}`
pub async fn status(
    State(state): State<Arc<WebAppState>>,
    AxumPath(launch_id): AxumPath<String>,
    req: Request,
) -> Response {
    let launch_identity = req.extensions().get::<VerifiedLaunchIdentity>().cloned();
    let verified_init = req
        .extensions()
        .get::<VerifiedInitDataFlag>()
        .copied()
        .is_some_and(|f| f.0);
    let user_identity = req.extensions().get::<VerifiedWebAppIdentity>().cloned();

    let Some(identity) = authorized_launch(launch_identity, verified_init, user_identity.as_ref())
    else {
        return unauthorized();
    };

    if launch_id != identity.launch_id {
        return with_no_store(not_found());
    }

    let db_path =
        match TelegramWebAppSubmissionStore::resolve_database_path(&state.config.data_directory) {
            Ok(p) => p,
            Err(_) => {
                return with_no_store(json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Не вдалося перевірити результат. Спробуйте ще раз.",
                ));
            }
        };

    let submission = match TelegramWebAppSubmissionStore::get(
        &db_path,
        identity.user_id,
        &launch_id,
        state.clock.now_utc(),
    )
    .await
    {
        Ok(Some(sub)) => sub,
        Ok(None) => return with_no_store(not_found()),
        Err(_) => {
            return with_no_store(json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Не вдалося перевірити результат. Спробуйте ще раз.",
            ));
        }
    };

    if submission.scope != identity.scope || submission.subscription_id != identity.subscription_id
    {
        return with_no_store(not_found());
    }

    with_no_store(submission_response(&submission, StatusCode::OK))
}

fn authorized_launch(
    launch: Option<VerifiedLaunchIdentity>,
    verified_init: bool,
    user: Option<&VerifiedWebAppIdentity>,
) -> Option<VerifiedLaunchIdentity> {
    let identity = launch?;
    if verified_init && user.is_some_and(|u| u.user_id == identity.user_id) {
        Some(identity)
    } else {
        None
    }
}

fn is_valid_payload(
    root: &IndexMap<String, Value>,
    identity: &VerifiedLaunchIdentity,
    launch_header: &str,
) -> bool {
    let str_val = |name: &str| root.get(name).and_then(Value::as_str);

    if str_val("launchId") != Some(identity.launch_id.as_str())
        || str_val("launchToken") != Some(launch_header)
    {
        return false;
    }

    let kind = str_val("type");
    if identity.scope == CATALOG_SCOPE {
        return matches!(kind, Some("addressSelection" | "groupSelection"))
            && str_val("regionId").is_some_and(|r| {
                let len = r.encode_utf16().count();
                len > 0 && len <= 100
            });
    }

    identity.scope == SUBSCRIPTION_SCOPE
        && matches!(
            kind,
            Some("postAppearanceSettings" | "subscriptionSettings")
        )
        && str_val("subscriptionId") == Some(identity.subscription_id.as_str())
        && root.get("settings").is_some_and(Value::is_object)
        && (kind != Some("subscriptionSettings")
            || root.get("preferences").is_some_and(Value::is_object))
}

async fn validate_image_template(
    root: &IndexMap<String, Value>,
    identity: &VerifiedLaunchIdentity,
    state: &WebAppState,
) -> Result<(), String> {
    if identity.scope != SUBSCRIPTION_SCOPE {
        return Ok(());
    }
    let Some(settings) = root.get("settings").and_then(Value::as_object) else {
        return Ok(());
    };

    let mut properties: HashMap<String, &Value> = HashMap::new();
    for (name, val) in settings {
        let lower = name.to_ascii_lowercase();
        if properties.contains_key(&lower) {
            return Err(format!("Налаштування містять повторене поле: {name}."));
        }
        properties.insert(lower, val);
    }

    let mut template_id = "standard".to_string();
    if let Some(selection) = properties.get("imagetemplateid") {
        match selection {
            Value::String(s) => {
                template_id = state.template_backend.normalize_template_id(Some(s));
            }
            Value::Null => {
                template_id = state.template_backend.normalize_template_id(None);
            }
            _ => return Err("Некоректний вибір шаблону зображення.".to_string()),
        }
    }

    let mut html: Option<&str> = None;
    let has_custom_key = properties.contains_key("customimagetemplatehtml");
    if let Some(template) = properties.get("customimagetemplatehtml") {
        match template {
            Value::String(s) => html = Some(s.as_str()),
            Value::Null => html = None,
            _ => return Err("HTML-шаблон має бути текстом HTML-документа.".to_string()),
        }
    }

    if let Some(raw_html) = html.filter(|s| !s.trim().is_empty()) {
        let html_owned = raw_html.to_owned();
        let backend = Arc::clone(&state.template_backend);
        tokio::task::spawn_blocking(move || backend.validate_and_normalize_html(&html_owned))
            .await
            .map_err(|_| "Не вдалося перевірити HTML-шаблон.".to_string())??;
    } else if template_id == "custom" && has_custom_key {
        return Err("Завантажте власний HTML-шаблон перед збереженням.".to_string());
    }

    Ok(())
}

fn submission_response(submission: &TelegramWebAppSubmission, status_code: StatusCode) -> Response {
    let status = if submission.status == STATUS_PENDING || submission.status == STATUS_COMPLETED {
        submission.status.as_str()
    } else {
        STATUS_REJECTED
    };
    json_response(
        status_code,
        &json!({
            "submissionId": submission.launch_id,
            "status": status,
            "message": submission.message,
        }),
    )
}

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn unauthorized() -> Response {
    with_no_store(json_error(
        StatusCode::UNAUTHORIZED,
        "Відкрийте форму з повідомлення бота ще раз.",
    ))
}

fn not_found() -> Response {
    json_error(StatusCode::NOT_FOUND, "Надсилання не знайдено.")
}
