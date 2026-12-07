//! Website template-editor grant issuance, grant verification, and queued template application
//! (`announce`, `quiet`, `quiet-refresh`) with atomic rollback.
//!
//! Ported from `TelegramChannelOutageBotHostedService.TemplateEditor.cs`.

use std::cell::RefCell;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use url::Url;

use dtek_core::auth::TelegramWebAppLaunchIdentity;
use dtek_core::models::ChannelSubscriptionState;

use crate::error::BotResult;
use crate::fsm::helpers::{
    normalize_image_template_id, queue_interactive_sync, save_state_snapshot, try_read_json_str,
    webapp_url_for_template_editor, TEMPLATE_EDITOR_QUIET_REFRESH_KIND,
    TEMPLATE_EDITOR_SUBMISSION_SCOPE, TEMPLATE_EDITOR_SYNC_KIND,
};
use crate::fsm::post_appearance::{
    has_post_appearance_changed, normalize_post_appearance_settings,
};
use crate::outage_text::is_no_outages_notice_content_hash;
use crate::ports::{BotPorts, BotRuntimeConfig, WebAppSubmissionRow};
use crate::state::BotRuntimeState;

const TEMPLATE_EDITOR_GRANT_REUSE_SECS: i64 = 3600;

/// Issues (or reuses within 1 hour) a 24h website template-editor grant for `subscription`
/// (`TemplateEditor.cs:22-48`).
pub async fn issue_template_editor_grant(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    subscription: &ChannelSubscriptionState,
) -> Option<String> {
    if subscription.owner_user_id <= 0 {
        return None;
    }
    let now = Utc::now();
    {
        let s = state.borrow();
        if let Some((owner_id, token, issued_at)) = s
            .recent_template_editor_grants
            .get(&subscription.subscription_id)
        {
            if *owner_id == subscription.owner_user_id
                && now >= *issued_at
                && now - *issued_at < Duration::seconds(TEMPLATE_EDITOR_GRANT_REUSE_SECS)
            {
                return Some(token.clone());
            }
        }
    }

    let db_path = config.state_db_path();
    let token = ports
        .ops_store
        .issue_template_editor_grant(
            &db_path,
            subscription.owner_user_id,
            &subscription.subscription_id,
            now,
        )
        .await
        .ok()?;

    {
        let mut s = state.borrow_mut();
        s.recent_template_editor_grants.retain(|_, (_, _, issued)| {
            now - *issued < Duration::seconds(TEMPLATE_EDITOR_GRANT_REUSE_SECS)
        });
        s.recent_template_editor_grants.insert(
            subscription.subscription_id.clone(),
            (subscription.owner_user_id, token.clone(), now),
        );
    }
    Some(token)
}

/// Builds the HTTPS website template-editor URL bound to `grant` (`TemplateEditor.cs:50-57`).
#[must_use]
pub fn build_template_editor_url(
    config: &BotRuntimeConfig,
    subscription: &ChannelSubscriptionState,
    grant: Option<&str>,
) -> Option<String> {
    let grant = grant?;
    if !config.bot.setup_web_app_enabled {
        return None;
    }
    let parsed = Url::parse(config.bot.setup_web_app_url.trim()).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    webapp_url_for_template_editor(
        &config.bot.setup_web_app_url,
        subscription.is_all_groups_subscription,
        grant,
    )
    .ok()
}

/// Authorizes an inbox row of scope `template_editor` against the bot-issued grant table
/// (`TemplateEditor.cs:60-81`).
pub async fn validate_template_editor_submission(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    submission: &WebAppSubmissionRow,
    now_utc: DateTime<Utc>,
) -> BotResult<Option<TelegramWebAppLaunchIdentity>> {
    let Ok(root) = crate::fsm::webapp::parse_json_unique_keys(&submission.payload_json) else {
        return Ok(None);
    };
    if !root.is_object()
        || try_read_json_str(&root, "type").as_deref() != Some("templateEditorApply")
    {
        return Ok(None);
    }
    let Some(grant_hash) = try_read_json_str(&root, "grantHash").filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(sub_id) = try_read_json_str(&root, "subscriptionId") else {
        return Ok(None);
    };
    if sub_id != submission.subscription_id || submission.expires_at_utc <= now_utc {
        return Ok(None);
    }

    let db_path = config.state_db_path();
    let Some(grant) = ports
        .ops_store
        .find_template_editor_grant_by_hash(&db_path, &grant_hash, now_utc)
        .await?
    else {
        return Ok(None);
    };

    if grant.owner_user_id != submission.user_id
        || grant.subscription_id != submission.subscription_id
    {
        return Ok(None);
    }

    Ok(Some(TelegramWebAppLaunchIdentity {
        user_id: submission.user_id,
        scope: TEMPLATE_EDITOR_SUBMISSION_SCOPE.to_string(),
        subscription_id: submission.subscription_id.clone(),
        expires_at_utc: submission.expires_at_utc,
        launch_id: submission.launch_id.clone(),
    }))
}

/// Applies a validated template-editor submission (`announce`, `quiet`, `quiet-refresh`)
/// transactionally with full rollback on error (`TemplateEditor.cs:83-175`).
pub async fn apply_queued_template_editor(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    identity: &TelegramWebAppLaunchIdentity,
    payload: &str,
) -> BotResult<(bool, String)> {
    let Ok(root) = crate::fsm::webapp::parse_json_unique_keys(payload) else {
        return Ok((
            false,
            "Не вдалося прочитати шаблон. Спробуйте зберегти ще раз.".to_string(),
        ));
    };
    let template_id = try_read_json_str(&root, "imageTemplateId");
    let html = try_read_json_str(&root, "customImageTemplateHtml");
    let delivery = match try_read_json_str(&root, "delivery").as_deref() {
        Some("quiet") => "quiet",
        Some("quiet-refresh") => "quiet-refresh",
        _ => "announce",
    };
    let normalized_id = normalize_image_template_id(template_id.as_deref());

    let (
        previous_appearance,
        previous_updated_at,
        previous_identities,
        validation_error,
        unchanged,
    ) = {
        let mut s = state.borrow_mut();
        let Some(sub) = s
            .persistent
            .subscriptions
            .get_mut(&identity.subscription_id)
        else {
            return Ok((
                false,
                "Підключення не знайдено або доступ втрачено.".to_string(),
            ));
        };
        if sub.owner_user_id != identity.user_id {
            return Ok((
                false,
                "Підключення не знайдено або доступ втрачено.".to_string(),
            ));
        }

        let prev_pa = sub.post_appearance_settings.clone();
        let prev_upd = sub.updated_at_utc;
        let mut settings = prev_pa.clone().unwrap_or_default();
        settings.image_template_id = normalized_id.clone();
        if normalized_id == "custom" {
            settings.custom_image_template_html = html;
        }

        let mut val_err = None;
        if let Err(err) = normalize_post_appearance_settings(&mut settings, ports.renderer.as_ref())
        {
            val_err = Some(err);
        }

        let unchanged =
            val_err.is_none() && !has_post_appearance_changed(prev_pa.as_ref(), Some(&settings));
        let mut prev_ids: Vec<(String, String)> = Vec::new();

        if val_err.is_none() && !unchanged {
            sub.post_appearance_settings = Some(settings);
            sub.updated_at_utc = Utc::now();
            if delivery != "announce" {
                let drawn_in = ports.renderer.image_template_identity(sub);
                for (day_key, day) in &mut sub.day_messages {
                    if day.message_id > 0
                        && !is_no_outages_notice_content_hash(Some(&day.content_hash))
                    {
                        prev_ids.push((day_key.clone(), day.image_template_identity.clone()));
                        day.image_template_identity = drawn_in.clone();
                    }
                }
            }
            s.state_dirty = true;
            s.mark_pending_webapp_submission_accepted();
        }

        (prev_pa, prev_upd, prev_ids, val_err, unchanged)
    };

    if let Some(err) = validation_error {
        return Ok((false, err));
    }
    if unchanged {
        return Ok((
            true,
            "Змін немає: у боті вже цей шаблон, пости не змінювались.".to_string(),
        ));
    }

    if let Err(err) = save_state_snapshot(state, ports, config).await {
        let mut s = state.borrow_mut();
        if let Some(sub) = s
            .persistent
            .subscriptions
            .get_mut(&identity.subscription_id)
        {
            sub.post_appearance_settings = previous_appearance;
            sub.updated_at_utc = previous_updated_at;
            for (day_key, old_identity) in previous_identities {
                if let Some(day) = sub.day_messages.get_mut(&day_key) {
                    day.image_template_identity = old_identity;
                }
            }
        }
        s.discard_pending_webapp_submission_accepted();
        s.state_dirty = true;
        s.publish_snapshot();
        return Err(err);
    }

    // Verify receipt durability via state_store.
    let receipt_verified = {
        let receipt = state.borrow().active_queued_webapp_receipt.clone();
        if let Some(r) = receipt {
            ports
                .state_store
                .has_accepted_webapp_submission(
                    &config.state_db_path(),
                    r.user_id,
                    &r.launch_id,
                    &r.payload_hash,
                )
                .await?
        } else {
            true
        }
    };
    if !receipt_verified {
        return Ok((
            false,
            "Не вдалося зберегти шаблон. Спробуйте ще раз.".to_string(),
        ));
    }

    let current_sub = {
        let s = state.borrow();
        s.persistent
            .subscriptions
            .get(&identity.subscription_id)
            .cloned()
    };
    let Some(subscription) = current_sub else {
        return Ok((true, "Шаблон збережено в боті.".to_string()));
    };

    if delivery == "quiet" {
        return Ok((
            true,
            "Шаблон збережено тихо. Опубліковані пости не змінено, новий вигляд буде в наступних."
                .to_string(),
        ));
    }
    if delivery == "quiet-refresh" {
        if !subscription.enabled || previous_identities.is_empty() {
            return Ok((
                true,
                "Шаблон збережено тихо. Опублікованих зображень для оновлення немає.".to_string(),
            ));
        }
        let queued = queue_interactive_sync(
            state,
            ports,
            config,
            subscription.owner_user_id,
            subscription.owner_user_id,
            Some(&subscription.subscription_id),
            false,
            TEMPLATE_EDITOR_QUIET_REFRESH_KIND,
        )
        .await;
        let msg = if queued.starts_with("Перевірк") {
            "Шаблон збережено тихо. Зображення в актуальних постах оновлюються на місці, без нових повідомлень.".to_string()
        } else {
            format!("Шаблон збережено тихо. {queued}")
        };
        return Ok((true, msg));
    }

    let refresh = queue_template_refresh(state, ports, config, &subscription).await;
    Ok((true, format!("Шаблон збережено в боті. {refresh}")))
}

/// Queues a template-refresh interactive sync when a subscription is enabled and has published days
/// (`TemplateEditor.cs:205-216`).
pub async fn queue_template_refresh(
    state: &Rc<RefCell<BotRuntimeState>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    subscription: &ChannelSubscriptionState,
) -> String {
    if !subscription.enabled {
        return "Надсилання в цей чат призупинено, тому пости не оновлюються.".to_string();
    }
    if subscription.day_messages.is_empty() {
        return "Новий вигляд з'явиться в наступному пості з графіком.".to_string();
    }
    let queued = queue_interactive_sync(
        state,
        ports,
        config,
        subscription.owner_user_id,
        subscription.owner_user_id,
        Some(&subscription.subscription_id),
        false,
        TEMPLATE_EDITOR_SYNC_KIND,
    )
    .await;
    if queued.starts_with("Перевірку додано") || queued.starts_with("Перевірка вже")
    {
        "Останні пости в чаті оновлюються, бот повідомить про результат.".to_string()
    } else {
        queued
    }
}
