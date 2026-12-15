use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_DISPOSITION, CONTENT_TYPE, RETRY_AFTER,
};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Duration;
use serde::Serialize;
use serde_json::{json, Value};
use tracing::warn;

use dtek_core::auth::TelegramWebAppLaunchToken;
use dtek_storage::template_editor_grants::TEMPLATE_EDITOR_SUBMISSION_SCOPE;
use dtek_storage::{
    PostAppearanceSettingsDto, PostSettingsLoadResult, SubmissionLaunchIdentity,
    SubscriptionCapabilitiesDto, SubscriptionPostSettingsInfo, SubscriptionPreferencesDto,
    TelegramWebAppSubmissionEnqueueResult, TelegramWebAppSubmissionStore, TemplateEditorGrant,
    TemplateEditorGrantStore,
};

use crate::auth::{DRAFT_TOKEN_HEADER, GRANT_HEADER};
use crate::draft_store::normalize_file_name;
use crate::problem_details::{json_error, json_error_with_code};
use crate::rate_limit::VerifiedWebAppIdentity;
use crate::routes::core_catalog::first_query_value;
use crate::routes::{
    apply_no_store_nosniff, content_length_exceeds, content_type_media_type, json_ok,
    json_response, read_bounded_body, single_header_str,
};
use crate::state::WebAppState;
use crate::strict_json::{parse_bounded_form, parse_strict_json_object};

const MAXIMUM_REQUEST_BYTES: usize = 2 * 1024 * 1024;
const APPLY_LIFETIME_MINUTES: i64 = 10;
const VALID_DELIVERIES: &[&str] = &["announce", "quiet", "quiet-refresh"];

/// `GET /{p}/template-editor/catalog?scope=address|region`
pub async fn catalog(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let scope =
        first_query_value(req.uri().query(), "scope").unwrap_or_else(|| "address".to_string());
    if scope != "address" && scope != "region" {
        return with_no_store_nosniff(invalid_scope());
    }

    let is_region = scope == "region";
    let demo_info = SubscriptionPostSettingsInfo {
        subscription_id: String::new(),
        address_label: if is_region {
            "Приклад області".to_string()
        } else {
            "Приклад адреси".to_string()
        },
        group_key: Some(if is_region { "" } else { "GPV1.1" }.to_string()),
        group_label: Some(
            if is_region {
                "Усі групи"
            } else {
                "Група 1.1"
            }
            .to_string(),
        ),
        region_id: String::new(),
        is_all_groups_subscription: is_region,
        is_group_only_subscription: false,
        settings: PostAppearanceSettingsDto::default(),
        preferences: SubscriptionPreferencesDto {
            enabled: true,
            notify_on_schedule_changes: true,
            notify_on_outage_info_changes: false,
            dtek_outage_emergency_only: false,
            notify_on_restoration_time_changes: true,
            reminder_minutes: 0,
            delete_old_message_on_schedule_update: false,
        },
        capabilities: SubscriptionCapabilitiesDto {
            schedule_reminders: false,
            house_outage_notifications: false,
        },
        destination_label: String::new(),
    };

    let items: Vec<_> = state
        .template_backend
        .build_preview_catalog(&demo_info)
        .await
        .into_iter()
        .filter(|preset| !state.template_backend.is_retired(&preset.id, &demo_info))
        .collect();

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct CatalogResponse<'a> {
        scope: &'a str,
        image_template_default_css: &'a str,
        image_templates: Vec<crate::backend::ScheduleTemplatePreviewItem>,
    }

    with_no_store_nosniff(json_ok(&CatalogResponse {
        scope: &scope,
        image_template_default_css: state.template_backend.default_css(),
        image_templates: items,
    }))
}

/// `GET /{p}/template-editor/draft`
pub async fn read_draft(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let token = single_header_str(req.headers(), DRAFT_TOKEN_HEADER);
    match state.draft_store.read(token) {
        Some(draft) => with_no_store_nosniff(json_ok(&draft)),
        None => with_no_store_nosniff(json_error(
            StatusCode::NOT_FOUND,
            "Посилання на чернетку вже недоступне. Відкрийте редактор із бота ще раз або імпортуйте HTML.",
        )),
    }
}

/// `GET|HEAD /{p}/template-editor/download/{token}`
/// Emits `Access-Control-Allow-Origin: https://web.telegram.org` ONLY on this route.
pub async fn download_draft(
    State(state): State<Arc<WebAppState>>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    let mut resp = match state.draft_store.read(Some(&token)) {
        Some(draft) => html_attachment_response(draft.html.into_bytes(), &draft.file_name),
        None => json_error(
            StatusCode::NOT_FOUND,
            "Посилання на файл уже недоступне. Створіть нове завантаження.",
        ),
    };
    apply_no_store_nosniff(resp.headers_mut());
    resp.headers_mut().insert(
        ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("https://web.telegram.org"),
    );
    resp
}

/// `POST /{p}/template-editor-sessions`
pub async fn create_draft(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let Some(identity) = req.extensions().get::<VerifiedWebAppIdentity>().cloned() else {
        return with_no_store_nosniff(StatusCode::UNAUTHORIZED.into_response());
    };

    let input = match read_editor_input(req, false).await {
        Ok(inp) => inp,
        Err(err_resp) => return with_no_store_nosniff(err_resp),
    };

    let scope = input.scope.as_deref().unwrap_or("");
    if scope != "address" && scope != "region" {
        return with_no_store_nosniff(invalid_scope());
    }

    let html_owned = input.html.unwrap_or_default();
    let scope_owned = scope.to_string();
    let filename_owned = input.filename;
    let draft_store = Arc::clone(&state.draft_store);
    let template_backend = Arc::clone(&state.template_backend);
    let user_id = identity.user_id;

    let create_res = tokio::task::spawn_blocking(move || {
        draft_store.create_with_validator(
            user_id,
            &html_owned,
            &scope_owned,
            filename_owned.as_deref(),
            |raw| template_backend.validate_and_normalize_html(raw),
        )
    })
    .await;

    let session = match create_res {
        Ok(Ok(Some(sess))) => sess,
        Ok(Ok(None)) => {
            let mut resp = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Забагато відкритих чернеток. Спробуйте пізніше або відкрийте редактор без перенесення шаблону.",
            );
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("60"));
            return with_no_store_nosniff(resp);
        }
        Ok(Err(msg)) => return with_no_store_nosniff(invalid_template(&msg)),
        Err(_) => return with_no_store_nosniff(unavailable()),
    };

    let now = state.clock.now_utc();
    let assistant = match state.assistant_sessions.create(identity.user_id, now).await {
        Ok(sess) => sess,
        Err(_) => {
            warn!("Could not create the private template assistant session.");
            None
        }
    };

    let api_prefix = state.config.normalized_api_prefix();
    let download_path = format!("/{api_prefix}/template-editor/download/{}", session.token);

    with_no_store_nosniff(json_response(
        StatusCode::CREATED,
        &json!({
            "token": session.token,
            "expiresAt": session.expires_at,
            "fileName": session.file_name,
            "assistantToken": assistant.as_ref().map(|a| a.token.as_str()),
            "assistantExpiresAt": assistant.as_ref().map(|a| a.expires_at),
            "downloadPath": download_path,
        }),
    ))
}

/// `POST /{p}/template-editor/download`
pub async fn download_post(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let input = match read_editor_input(req, true).await {
        Ok(inp) => inp,
        Err(err_resp) => return with_no_store_nosniff(err_resp),
    };

    let raw_html = input.html.unwrap_or_default();
    let template_backend = Arc::clone(&state.template_backend);
    let normalized =
        match tokio::task::spawn_blocking(move || template_backend.validate_and_normalize_html(&raw_html)).await {
            Ok(Ok(h)) => h,
            Ok(Err(msg)) => return with_no_store_nosniff(invalid_template(&msg)),
            Err(_) => return with_no_store_nosniff(unavailable()),
        };
    let filename = normalize_file_name(input.filename.as_deref());
    with_no_store_nosniff(html_attachment_response(normalized.into_bytes(), &filename))
}

// Match the address line used for publication, including an intentionally empty label.
fn preview_address_label<'a>(address: &'a str, settings: &'a PostAppearanceSettingsDto) -> &'a str {
    if !settings.show_address_line {
        return "";
    }
    settings
        .custom_address_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| address.trim())
}

/// `GET /{p}/template-editor/subscription`
pub async fn read_subscription(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let grant = match resolve_grant(&state, req.headers()).await {
        Ok(Some(g)) => g,
        Ok(None) => return with_no_store_nosniff(expired_grant()),
        Err(()) => return with_no_store_nosniff(unavailable()),
    };

    let state_db = state.config.state_database_path();
    match state
        .owner_store
        .is_owner(&state_db, &grant.subscription_id, grant.owner_user_id)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return with_no_store_nosniff(json_error(
                StatusCode::NOT_FOUND,
                "Підключення не знайдено. Відкрийте редактор із бота ще раз.",
            ));
        }
        Err(_) => return with_no_store_nosniff(unavailable()),
    }

    let info = match state
        .post_settings_store
        .load(&state_db, &grant.subscription_id)
        .await
    {
        Ok(PostSettingsLoadResult::Success(info)) => info,
        Ok(_) => {
            return with_no_store_nosniff(json_error(
                StatusCode::NOT_FOUND,
                "Підключення не знайдено. Відкрийте редактор із бота ще раз.",
            ));
        }
        Err(_) => return with_no_store_nosniff(unavailable()),
    };

    let want_assistant = first_query_value(req.uri().query(), "assistant").as_deref() == Some("1");
    let assistant = if want_assistant {
        match state
            .assistant_sessions
            .create(grant.owner_user_id, state.clock.now_utc())
            .await
        {
            Ok(sess) => sess,
            Err(_) => {
                warn!("Could not create the private template assistant session.");
                None
            }
        }
    } else {
        None
    };

    let all = state.template_backend.build_preview_catalog(&info).await;
    let group_keys = if info.is_all_groups_subscription {
        let known = state.config.known_region_keys();
        let selected = &info.settings.selected_group_keys;
        state
            .region_groups
            .get(Some(&info.region_id), &known)
            .await
            .map(|mut keys| {
                if !selected.is_empty() {
                    keys.retain(|key| selected.contains(key));
                }
                keys
            })
    } else {
        None
    };

    let unsuitable =
        state
            .template_backend
            .unsuitable_for(&all, &info, group_keys.as_ref().map(Vec::len));
    let unsuitable_set: HashSet<&str> = unsuitable.iter().map(String::as_str).collect();
    let catalog: Vec<_> = all
        .into_iter()
        .filter(|preset| {
            !unsuitable_set.contains(preset.id.as_str())
                && !state.template_backend.is_retired(&preset.id, &info)
        })
        .collect();

    let normalized_id = state
        .template_backend
        .normalize_template_id(Some(&info.settings.image_template_id));
    let has_custom_html = info
        .settings
        .custom_image_template_html
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());

    let current = if normalized_id == "custom" && has_custom_html {
        None
    } else {
        catalog
            .iter()
            .find(|p| p.id == normalized_id)
            .or_else(|| catalog.iter().find(|p| p.id == "standard"))
    };

    let current_preset_id = current.map(|p| p.id.as_str());
    let current_html = current
        .map(|p| p.html.as_str())
        .or(info.settings.custom_image_template_html.as_deref());

    let image_templates: Vec<_> = catalog
        .iter()
        .map(|preset| {
            json!({
                "id": preset.id,
                "label": preset.label,
                "description": preset.description,
                "html": preset.html,
            })
        })
        .collect();

    with_no_store_nosniff(json_ok(&json!({
        "scope": if info.is_all_groups_subscription { "region" } else { "address" },
        "presetId": current_preset_id,
        "html": current_html,
        "expiresAt": grant.expires_at_utc,
        "assistantToken": assistant.as_ref().map(|a| a.token.as_str()),
        "assistantExpiresAt": assistant.as_ref().map(|a| a.expires_at),
        "subscription": {
            "addressLabel": preview_address_label(&info.address_label, &info.settings),
            "groupKey": info.group_key,
            "groupLabel": info.group_label,
            "regionId": info.region_id,
            "isAllGroupsSubscription": info.is_all_groups_subscription,
            "isGroupOnlySubscription": info.is_group_only_subscription,
            "destinationLabel": info.destination_label,
            "groupKeys": group_keys,
            "selectedGroupsOnly": !info.settings.selected_group_keys.is_empty(),
        },
        "imageTemplateDefaultCss": state.template_backend.default_css(),
        "unsuitableImageTemplates": unsuitable,
        "imageTemplates": image_templates,
    })))
}

/// `POST /{p}/template-editor/apply`
pub async fn apply(State(state): State<Arc<WebAppState>>, req: Request) -> Response {
    let grant_raw = single_header_str(req.headers(), GRANT_HEADER)
        .unwrap_or("")
        .to_string();
    let grant = match resolve_grant(&state, req.headers()).await {
        Ok(Some(g)) => g,
        Ok(None) => return with_no_store_nosniff(expired_grant()),
        Err(()) => return with_no_store_nosniff(unavailable()),
    };

    let input = match read_editor_input(req, false).await {
        Ok(inp) => inp,
        Err(err_resp) => return with_no_store_nosniff(err_resp),
    };

    let state_db = state.config.state_database_path();
    match state
        .owner_store
        .is_owner(&state_db, &grant.subscription_id, grant.owner_user_id)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return with_no_store_nosniff(json_error(
                StatusCode::NOT_FOUND,
                "Підключення не знайдено. Відкрийте редактор із бота ще раз.",
            ));
        }
        Err(_) => return with_no_store_nosniff(unavailable()),
    }

    let raw_html = input.html.unwrap_or_default();
    let template_backend = Arc::clone(&state.template_backend);
    let html =
        match tokio::task::spawn_blocking(move || template_backend.validate_and_normalize_html(&raw_html)).await {
            Ok(Ok(h)) => h,
            Ok(Err(msg)) => return with_no_store_nosniff(invalid_template(&msg)),
            Err(_) => return with_no_store_nosniff(unavailable()),
        };

    let info = match state
        .post_settings_store
        .load(&state_db, &grant.subscription_id)
        .await
    {
        Ok(PostSettingsLoadResult::Success(info)) => info,
        Ok(_) => {
            return with_no_store_nosniff(json_error(
                StatusCode::NOT_FOUND,
                "Підключення не знайдено. Відкрийте редактор із бота ще раз.",
            ));
        }
        Err(_) => return with_no_store_nosniff(unavailable()),
    };

    let claimed_preset = input.preset_id.as_deref().filter(|s| !s.is_empty());
    let matched_preset = if let Some(wanted) = claimed_preset {
        state
            .template_backend
            .build_preview_catalog(&info)
            .await
            .into_iter()
            .find(|item| item.id == wanted)
    } else {
        None
    };
    let preset_matches = if let Some(preset) = matched_preset.as_ref() {
        let preset_html = preset.html.clone();
        let html_for_cmp = html.clone();
        let backend_for_cmp = Arc::clone(&state.template_backend);
        tokio::task::spawn_blocking(move || {
            backend_for_cmp
                .validate_and_normalize_html(&preset_html)
                .is_ok_and(|normalized| normalized == html_for_cmp)
        })
        .await
        .unwrap_or(false)
    } else {
        false
    };

    let template_id = if preset_matches {
        matched_preset
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "custom".to_string())
    } else {
        "custom".to_string()
    };

    let delivery = input
        .delivery
        .as_deref()
        .filter(|d| VALID_DELIVERIES.contains(d))
        .unwrap_or("announce");

    let payload_value = json!({
        "type": "templateEditorApply",
        "grantHash": TemplateEditorGrantStore::hash_token(&grant_raw),
        "subscriptionId": grant.subscription_id,
        "imageTemplateId": template_id,
        "customImageTemplateHtml": if preset_matches { Value::Null } else { Value::String(html) },
        "delivery": delivery,
    });
    let payload = match serde_json::to_string(&payload_value) {
        Ok(s) => s,
        Err(_) => return with_no_store_nosniff(unavailable()),
    };

    let now = state.clock.now_utc();
    let launch_id = new_launch_id();
    let identity = SubmissionLaunchIdentity {
        user_id: grant.owner_user_id,
        launch_id: launch_id.clone(),
        scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
        subscription_id: grant.subscription_id.clone(),
        expires_at_utc: now + Duration::minutes(APPLY_LIFETIME_MINUTES),
    };

    let inbox_db =
        match TelegramWebAppSubmissionStore::resolve_database_path(&state.config.data_directory) {
            Ok(p) => p,
            Err(_) => return with_no_store_nosniff(unavailable()),
        };

    match TelegramWebAppSubmissionStore::enqueue(&inbox_db, identity, payload, now).await {
        Ok(TelegramWebAppSubmissionEnqueueResult::Busy) => {
            let mut resp = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Попереднє збереження ще обробляється. Спробуйте за кілька секунд.",
            );
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("5"));
            with_no_store_nosniff(resp)
        }
        Ok(_) => with_no_store_nosniff(json_response(
            StatusCode::ACCEPTED,
            &json!({
                "submissionId": launch_id,
                "status": "pending",
                "templateId": template_id,
                "message": "Шаблон передано боту.",
            }),
        )),
        Err(_) => with_no_store_nosniff(unavailable()),
    }
}

/// `GET /{p}/template-editor/apply/{submissionId}`
pub async fn apply_status(
    State(state): State<Arc<WebAppState>>,
    AxumPath(submission_id): AxumPath<String>,
    req: Request,
) -> Response {
    let grant = match resolve_grant(&state, req.headers()).await {
        Ok(Some(g)) => g,
        Ok(None) => return with_no_store_nosniff(expired_grant()),
        Err(()) => return with_no_store_nosniff(unavailable()),
    };

    let inbox_db =
        match TelegramWebAppSubmissionStore::resolve_database_path(&state.config.data_directory) {
            Ok(p) => p,
            Err(_) => return with_no_store_nosniff(unavailable()),
        };

    let submission = match TelegramWebAppSubmissionStore::get(
        &inbox_db,
        grant.owner_user_id,
        &submission_id,
        state.clock.now_utc(),
    )
    .await
    {
        Ok(Some(sub)) => sub,
        Ok(None) => {
            return with_no_store_nosniff(json_error(
                StatusCode::NOT_FOUND,
                "Збереження не знайдено.",
            ));
        }
        Err(_) => return with_no_store_nosniff(unavailable()),
    };

    if submission.scope != TEMPLATE_EDITOR_SUBMISSION_SCOPE
        || submission.subscription_id != grant.subscription_id
    {
        return with_no_store_nosniff(json_error(StatusCode::NOT_FOUND, "Збереження не знайдено."));
    }

    let status = if submission.status == "pending" || submission.status == "completed" {
        submission.status.as_str()
    } else {
        "rejected"
    };
    let message = submission.message.or_else(|| {
        if status == "rejected" {
            Some("Бот не встиг обробити збереження. Спробуйте ще раз.".to_string())
        } else {
            None
        }
    });

    with_no_store_nosniff(json_ok(&json!({
        "submissionId": submission_id,
        "status": status,
        "message": message,
    })))
}

async fn resolve_grant(
    state: &WebAppState,
    headers: &axum::http::HeaderMap,
) -> Result<Option<TemplateEditorGrant>, ()> {
    let Some(token) = single_header_str(headers, GRANT_HEADER) else {
        return Ok(None);
    };
    if !TemplateEditorGrantStore::is_well_formed(token) {
        return Ok(None);
    }
    let db_path = state.config.state_database_path();
    TemplateEditorGrantStore::find(&db_path, Some(token), state.clock.now_utc())
        .await
        .map_err(|_| ())
}

struct EditorInput {
    html: Option<String>,
    scope: Option<String>,
    filename: Option<String>,
    preset_id: Option<String>,
    delivery: Option<String>,
}

async fn read_editor_input(req: Request, allow_form: bool) -> Result<EditorInput, Response> {
    if content_length_exceeds(req.headers(), MAXIMUM_REQUEST_BYTES) {
        return Err(too_large());
    }
    let media_type = content_type_media_type(req.headers());
    let is_json = media_type.is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"));
    let is_form = allow_form
        && media_type
            .is_some_and(|ct| ct.eq_ignore_ascii_case("application/x-www-form-urlencoded"));
    if !is_json && !is_form {
        return Err(json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Потрібні дані HTML-шаблону у JSON або формі.",
        ));
    }

    let bytes = match read_bounded_body(req.into_body(), MAXIMUM_REQUEST_BYTES).await {
        Ok(Some(b)) => b,
        Ok(None) => return Err(too_large()),
        Err(()) => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Не вдалося прочитати HTML-шаблон.",
            ));
        }
    };

    if is_form {
        let fields = parse_bounded_form(&bytes, 4, 32, MAXIMUM_REQUEST_BYTES).map_err(|_| {
            json_error(StatusCode::BAD_REQUEST, "Не вдалося прочитати HTML-шаблон.")
        })?;
        let single_field = |name: &str| -> Option<String> {
            let vals = fields.get(name)?;
            if vals.len() == 1 {
                vals.first().cloned()
            } else {
                None
            }
        };
        // HTML form serialization expands textarea line breaks to CRLF. Restore LF.
        let html = single_field("html").map(|s| s.replace("\r\n", "\n"));
        return Ok(EditorInput {
            html,
            scope: single_field("scope"),
            filename: single_field("filename"),
            preset_id: single_field("presetId"),
            delivery: None,
        });
    }

    let map = parse_strict_json_object(&bytes, 4)
        .map_err(|_| json_error(StatusCode::BAD_REQUEST, "Не вдалося прочитати HTML-шаблон."))?;
    if map.len() > 5 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Не вдалося прочитати HTML-шаблон.",
        ));
    }
    let str_field = |name: &str| map.get(name).and_then(Value::as_str).map(ToOwned::to_owned);
    Ok(EditorInput {
        html: str_field("html"),
        scope: str_field("scope"),
        filename: str_field("filename"),
        preset_id: str_field("presetId"),
        delivery: str_field("delivery"),
    })
}

fn html_attachment_response(bytes: Vec<u8>, filename: &str) -> Response {
    let mut resp = (StatusCode::OK, bytes).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(disp) = HeaderValue::from_str(&format!(
        "attachment; filename={filename}; filename*=UTF-8''{filename}"
    )) {
        headers.insert(CONTENT_DISPOSITION, disp);
    }
    resp
}

fn new_launch_id() -> String {
    TelegramWebAppLaunchToken::new_launch_id()
}

fn with_no_store_nosniff(mut resp: Response) -> Response {
    apply_no_store_nosniff(resp.headers_mut());
    resp
}

fn invalid_scope() -> Response {
    json_error(
        StatusCode::BAD_REQUEST,
        "Оберіть тип графіка: address або region.",
    )
}

fn invalid_template(msg: &str) -> Response {
    json_error_with_code(StatusCode::BAD_REQUEST, msg, "invalid_template")
}

fn too_large() -> Response {
    json_error(StatusCode::PAYLOAD_TOO_LARGE, "Завеликий файл шаблону.")
}

fn expired_grant() -> Response {
    json_error_with_code(
        StatusCode::UNAUTHORIZED,
        "Посилання на редактор застаріло. Відкрийте редактор із меню «Вигляд поста» в боті ще раз.",
        "grant_expired",
    )
}

fn unavailable() -> Response {
    json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Не вдалося зв'язатися з ботом. Спробуйте ще раз за хвилину.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_public_alias_and_never_substitutes_for_hidden_address() {
        let mut settings = PostAppearanceSettingsDto::default();
        assert_eq!(preview_address_label("  Address ", &settings), "Address");
        settings.custom_address_text = Some("   ".into());
        assert_eq!(preview_address_label("Address", &settings), "Address");
        settings.custom_address_text = Some(" Office ".into());
        assert_eq!(preview_address_label("Address", &settings), "Office");
        settings.show_address_line = false;
        assert_eq!(preview_address_label("Address", &settings), "");
    }
}
