//! Direct OpenAI Chat Completions client (intent routing, address wizard, assistant facade).
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/OpenAiApiClient.cs`.
//! Uses a direct HTTP client that bypasses `ProviderProxy`, never follows redirects,
//! and never logs credentials, prompts, or response bodies.

use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::error::AssistantError;
use crate::http_util::{build_direct_http_client, read_bounded_bytes};
use crate::models::{AssistantAddressReply, OpenAiAssistantOptions};
use crate::power_mcp::{AssistantReplyRequest, PowerMcpAssistantClient};
use url::Url;

const MAX_CHAT_COMPLETION_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Parameters for a standalone OpenAI Chat Completions call (intent routing / address wizard).
#[derive(Debug, Clone)]
pub struct ChatCompletionRequest<'a> {
    pub system_prompt: &'a str,
    pub user_prompt: &'a str,
    pub temperature_override: Option<f64>,
    pub max_tokens_override: Option<i32>,
    pub purpose: Option<&'a str>,
}

/// Direct OpenAI Chat Completions API client + facade over `PowerMcpAssistantClient`.
#[derive(Clone)]
pub struct OpenAiApiClient {
    http: reqwest::Client,
    assistant: PowerMcpAssistantClient,
    #[cfg(test)]
    allow_test_http_loopback: bool,
}

impl OpenAiApiClient {
    pub fn new(assistant: PowerMcpAssistantClient) -> Result<Self, AssistantError> {
        Ok(Self {
            http: build_direct_http_client()?,
            assistant,
            #[cfg(test)]
            allow_test_http_loopback: false,
        })
    }

    pub fn with_http_client(http: reqwest::Client, assistant: PowerMcpAssistantClient) -> Self {
        Self {
            http,
            assistant,
            #[cfg(test)]
            allow_test_http_loopback: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_wiremock_tests(
        assistant: PowerMcpAssistantClient,
    ) -> Result<Self, AssistantError> {
        Ok(Self {
            http: build_direct_http_client()?,
            assistant,
            allow_test_http_loopback: true,
        })
    }

    fn validate_endpoint(&self, raw: &str) -> Option<Url> {
        #[cfg(test)]
        {
            crate::http_util::validate_endpoint_with_test_flag(raw, self.allow_test_http_loopback)
        }
        #[cfg(not(test))]
        {
            crate::http_util::validate_https_endpoint(raw)
        }
    }

    pub fn assistant(&self) -> &PowerMcpAssistantClient {
        &self.assistant
    }

    pub async fn create_assistant_reply(
        &self,
        options: &OpenAiAssistantOptions,
        user_id: i64,
        is_admin: bool,
        question: &str,
        cancel: CancellationToken,
    ) -> Result<String, AssistantError> {
        self.assistant
            .reply(options, user_id, is_admin, question, cancel)
            .await
    }

    pub async fn create_assistant_address_reply(
        &self,
        options: &OpenAiAssistantOptions,
        request: AssistantReplyRequest,
    ) -> Result<AssistantAddressReply, AssistantError> {
        self.assistant.reply_with_address(options, request).await
    }

    pub async fn reset_assistant(
        &self,
        user_id: i64,
        cancel: CancellationToken,
        options: Option<&OpenAiAssistantOptions>,
    ) -> Result<(), AssistantError> {
        self.assistant.reset(user_id, cancel, options).await
    }

    /// Calls OpenAI Chat Completions for intent routing or address wizard completions.
    /// Returns `Err(AssistantError::Cancelled)` if `cancel` is triggered; returns `Ok(None)`
    /// on disabled config, missing credentials, non-2xx responses, timeouts, or parse errors.
    pub async fn try_create_chat_completion_text(
        &self,
        options: &OpenAiAssistantOptions,
        request: ChatCompletionRequest<'_>,
        cancel: CancellationToken,
    ) -> Result<Option<String>, AssistantError> {
        let ChatCompletionRequest {
            system_prompt,
            user_prompt,
            temperature_override,
            max_tokens_override,
            purpose,
        } = request;
        let purpose_label = purpose
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("chat completion");

        let has_api_key = !options.open_ai_api_key.trim().is_empty();
        let has_url = !options.open_ai_chat_completions_url.trim().is_empty();
        let has_model = !options.open_ai_model.trim().is_empty();

        tracing::info!(
            purpose = purpose_label,
            open_ai_enabled = options.open_ai_enabled,
            has_api_key,
            has_url,
            has_model,
            system_prompt_chars = system_prompt.chars().count(),
            user_prompt_chars = user_prompt.chars().count(),
            "OpenAI chat completion request received."
        );

        if !options.open_ai_enabled {
            tracing::warn!(
                purpose = purpose_label,
                "OpenAI request skipped: OpenAiEnabled=false."
            );
            return Ok(None);
        }

        if !has_api_key || !has_url || !has_model {
            tracing::warn!(
                purpose = purpose_label,
                has_api_key,
                has_url,
                has_model,
                "OpenAI request skipped: missing configuration."
            );
            return Ok(None);
        }

        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }

        let timeout_seconds = options.open_ai_timeout_seconds.clamp(5, 300) as u64;
        let temperature = temperature_override
            .unwrap_or(options.open_ai_temperature)
            .clamp(0.0, 1.0);
        let max_tokens = max_tokens_override
            .unwrap_or(options.open_ai_max_tokens)
            .clamp(60, 32_000);
        let model_name = options.open_ai_model.trim();
        let request_max_completion_tokens = build_completion_token_budget(model_name, max_tokens);

        tracing::info!(
            purpose = purpose_label,
            model = model_name,
            timeout_sec = timeout_seconds,
            temperature,
            max_tokens,
            max_completion_tokens = request_max_completion_tokens,
            "OpenAI request started."
        );

        let payload = json!({
            "model": model_name,
            "temperature": temperature,
            "max_completion_tokens": request_max_completion_tokens,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });

        let body_bytes = match serde_json::to_vec(&payload) {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };

        let Some(endpoint_url) = self.validate_endpoint(&options.open_ai_chat_completions_url)
        else {
            tracing::warn!(
                purpose = purpose_label,
                "OpenAI request skipped: endpoint must be an absolute https URL without credentials or fragment."
            );
            return Ok(None);
        };

        let request = self
            .http
            .post(endpoint_url)
            .header(
                AUTHORIZATION,
                format!("Bearer {}", options.open_ai_api_key.trim()),
            )
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes);

        let send_fut = async {
            let response = request.send().await.map_err(|_| ())?;
            let status = response.status();
            let bytes = read_bounded_bytes(response, MAX_CHAT_COMPLETION_RESPONSE_BYTES)
                .await
                .map_err(|_| ())?;
            Ok::<(reqwest::StatusCode, Vec<u8>), ()>((status, bytes))
        };

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tracing::info!(purpose = purpose_label, "OpenAI request cancelled by token.");
                return Err(AssistantError::Cancelled);
            }
            res = tokio::time::timeout(Duration::from_secs(timeout_seconds), send_fut) => res,
        };

        let (status, bytes) = match outcome {
            Ok(Ok(pair)) => pair,
            Ok(Err(())) => {
                tracing::warn!(
                    purpose = purpose_label,
                    failure_type = "HttpRequestFailed",
                    "OpenAI request failed."
                );
                return Ok(None);
            }
            Err(_) => {
                tracing::warn!(
                    purpose = purpose_label,
                    failure_type = "Timeout",
                    "OpenAI request timed out."
                );
                return Ok(None);
            }
        };

        let body = String::from_utf8_lossy(&bytes);
        tracing::info!(
            purpose = purpose_label,
            status = status.as_u16(),
            response_chars = body.chars().count(),
            "OpenAI response received."
        );

        if let Some(meta) = try_extract_response_meta(&body) {
            tracing::info!(
                purpose = purpose_label,
                finish_reason = %meta.finish_reason,
                completion_tokens = meta.completion_tokens,
                reasoning_tokens = meta.reasoning_tokens,
                "OpenAI response meta."
            );
        }

        if !status.is_success() {
            tracing::warn!(
                purpose = purpose_label,
                status = status.as_u16(),
                "OpenAI request failed."
            );
            return Ok(None);
        }

        let Some(text) = try_extract_text(&body) else {
            tracing::warn!(purpose = purpose_label, "OpenAI returned empty payload.");
            return Ok(None);
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            tracing::warn!(purpose = purpose_label, "OpenAI returned empty payload.");
            return Ok(None);
        }

        tracing::info!(
            purpose = purpose_label,
            response_chars = trimmed.chars().count(),
            "OpenAI request succeeded."
        );
        Ok(Some(trimmed.to_owned()))
    }
}

/// Computes `max_completion_tokens` reserve matching `OpenAiApiClient.BuildCompletionTokenBudget`.
pub fn build_completion_token_budget(model_name: &str, response_token_target: i32) -> i32 {
    let normalized = model_name.trim().to_ascii_lowercase();
    let reasoning_heavy = normalized.contains("gpt-5") || normalized.starts_with('o');
    let reserve = if reasoning_heavy {
        response_token_target.max(160)
    } else {
        (response_token_target / 2).max(80)
    };
    response_token_target
        .saturating_add(reserve)
        .clamp(120, 64_000)
}

struct ResponseMeta {
    finish_reason: String,
    completion_tokens: i64,
    reasoning_tokens: i64,
}

fn try_extract_response_meta(body: &str) -> Option<ResponseMeta> {
    if body.trim().is_empty() {
        return None;
    }
    let root: Value = serde_json::from_str(body).ok()?;
    let finish_reason = root
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let usage = root.get("usage").and_then(Value::as_object);
    let completion_tokens = usage
        .and_then(|u| u.get("completion_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .and_then(|u| u.get("completion_tokens_details"))
        .and_then(Value::as_object)
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Some(ResponseMeta {
        finish_reason,
        completion_tokens,
        reasoning_tokens,
    })
}

fn try_extract_text(body: &str) -> Option<String> {
    if body.trim().is_empty() {
        return None;
    }
    let root: Value = serde_json::from_str(body).ok()?;
    let content = root
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .as_object()?
        .get("content")?;

    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                match item {
                    Value::String(s) => out.push_str(s),
                    Value::Object(map) => {
                        if let Some(t) = map.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                    _ => {}
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn completion_token_budget_matches_csharp_rules() {
        assert_eq!(360, build_completion_token_budget("gpt-5.2", 180));
        assert_eq!(280, build_completion_token_budget("o4-mini", 120));
        assert_eq!(270, build_completion_token_budget("gpt-4.1-mini", 180));
        assert_eq!(140, build_completion_token_budget("gpt-4.1-mini", 60));
        assert_eq!(64_000, build_completion_token_budget("gpt-5.2", 50_000));
    }

    #[tokio::test]
    async fn chat_completion_extracts_string_and_multipart_content_and_handles_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer test-openai-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "content": [
                            { "type": "text", "text": "  intent: " },
                            "schedule  "
                        ]
                    }
                }],
                "usage": {
                    "completion_tokens": 12,
                    "completion_tokens_details": { "reasoning_tokens": 4 }
                }
            })))
            .mount(&server)
            .await;

        let assistant = PowerMcpAssistantClient::new().unwrap();
        let client = OpenAiApiClient::for_wiremock_tests(assistant).unwrap();
        let opts = OpenAiAssistantOptions {
            open_ai_enabled: true,
            open_ai_api_key: "test-openai-key".to_owned(),
            open_ai_model: "gpt-5.2".to_owned(),
            open_ai_chat_completions_url: format!("{}/v1/chat/completions", server.uri()),
            ..Default::default()
        };

        let text = client
            .try_create_chat_completion_text(
                &opts,
                ChatCompletionRequest {
                    system_prompt: "system",
                    user_prompt: "user",
                    temperature_override: Some(0.05),
                    max_tokens_override: Some(120),
                    purpose: Some("intent routing"),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(Some("intent: schedule".to_owned()), text);

        // Disabled returns Ok(None) without calling HTTP
        let disabled = OpenAiAssistantOptions {
            open_ai_enabled: false,
            ..opts.clone()
        };
        assert_eq!(
            None,
            client
                .try_create_chat_completion_text(
                    &disabled,
                    ChatCompletionRequest {
                        system_prompt: "s",
                        user_prompt: "u",
                        temperature_override: None,
                        max_tokens_override: None,
                        purpose: None,
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap()
        );

        // Cancelled token returns Err(Cancelled)
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = client
            .try_create_chat_completion_text(
                &opts,
                ChatCompletionRequest {
                    system_prompt: "s",
                    user_prompt: "u",
                    temperature_override: None,
                    max_tokens_override: None,
                    purpose: None,
                },
                cancelled,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AssistantError::Cancelled));
    }

    #[tokio::test]
    async fn production_client_rejects_http_and_credentialed_urls_before_network() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let server = MockServer::start().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                hits_c.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
            })
            .mount(&server)
            .await;

        let assistant = PowerMcpAssistantClient::new().unwrap();
        let prod_client = OpenAiApiClient::new(assistant).unwrap();

        for bad_url in [
            format!("{}/v1/chat/completions", server.uri()),
            "https://user:pass@api.openai.com/v1/chat/completions".to_owned(),
            "https://api.openai.com/v1/chat/completions#frag".to_owned(),
        ] {
            let opts = OpenAiAssistantOptions {
                open_ai_enabled: true,
                open_ai_api_key: "sk-must-not-be-sent".to_owned(),
                open_ai_model: "gpt-5.2".to_owned(),
                open_ai_chat_completions_url: bad_url,
                ..Default::default()
            };
            let res = prod_client
                .try_create_chat_completion_text(
                    &opts,
                    ChatCompletionRequest {
                        system_prompt: "s",
                        user_prompt: "u",
                        temperature_override: None,
                        max_tokens_override: None,
                        purpose: Some("security test"),
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(res, None);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}
