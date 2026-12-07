//! Streamable HTTP MCP JSON-RPC 2.0 transport and principal header signing.
//!
//! Ported from `PowerMcpAssistantClient.cs` (`McpConnection` & `CreatePrincipalHeaders`).
//! Routes MCP requests via `ProviderProxy` (fail-closed, no auto-redirect, redacted headers),
//! supports both `application/json` and `text/event-stream` SSE responses with strict
//! 512 KiB pre-parse byte limits, and performs best-effort `DELETE` session teardown.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::AssistantError;
use crate::http_util::read_bounded_bytes;

pub const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MCP_USER_AGENT: &str = "Power-Telegram-Assistant/2.0";

pub(crate) static PERSONAL_TOOLS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "get_access",
        "list_sources",
        "get_schedule",
        "my_addresses",
        "address_state",
        "address_history",
        "search_addresses",
        "address_preview",
        "resolve_location",
        "get_operator_contacts",
    ])
});

pub(crate) static ADMIN_TOOLS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "list_databases",
        "list_tables",
        "describe_table",
        "read_rows",
        "query",
        "service_overview",
        "source_building_stats",
    ])
});

type HmacSha256 = Hmac<Sha256>;

/// Creates signed `X-Power-Context` and `X-Power-Signature` headers matching
/// `PowerMcpAssistantClient.CreatePrincipalHeaders` and the independent Python golden vector.
pub fn create_principal_headers(
    token: &str,
    user_id: i64,
    is_admin: bool,
    issued_unix: i64,
) -> Result<(String, String), AssistantError> {
    #[derive(Serialize)]
    struct PrincipalClaims {
        v: i32,
        telegram_id: i64,
        role: &'static str,
        iat: i64,
        exp: i64,
    }
    let exp = issued_unix
        .checked_add(120)
        .ok_or(AssistantError::Protocol)?;
    let claims = PrincipalClaims {
        v: 1,
        telegram_id: user_id,
        role: if is_admin { "admin" } else { "user" },
        iat: issued_unix,
        exp,
    };
    let payload_bytes = serde_json::to_vec(&claims).map_err(|_| AssistantError::Protocol)?;
    let context = URL_SAFE_NO_PAD.encode(payload_bytes);

    let ascii_token: Vec<u8> = token
        .chars()
        .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
        .collect();
    let key = Sha256::digest(&ascii_token);
    let mut mac = HmacSha256::new_from_slice(&key).map_err(|_| AssistantError::Protocol)?;
    mac.update(context.as_bytes());
    let sig_bytes = mac.finalize().into_bytes();
    let signature = URL_SAFE_NO_PAD.encode(sig_bytes);
    Ok((context, signature))
}

/// Returns true iff `tool == "source_building_stats"` with a concrete, non-wildcard `source_id`.
pub(crate) fn is_scoped_building_statistics(tool: &str, arguments: &Value) -> bool {
    if tool != "source_building_stats" {
        return false;
    }
    let Some(source) = arguments.get("source_id").and_then(Value::as_str) else {
        return false;
    };
    let trimmed = source.trim();
    !trimmed.is_empty() && trimmed != "all" && trimmed != "*"
}

/// One Streamable HTTP MCP session bound to a single authenticated Telegram principal.
pub(crate) struct McpConnection {
    http: reqwest::Client,
    uri: Url,
    token: String,
    user_id: i64,
    is_admin: bool,
    timeout: Duration,
    statistics_timeout: Duration,
    session_id: Option<String>,
    protocol_version: String,
    next_id: i64,
}

impl McpConnection {
    pub(crate) fn new(
        http: reqwest::Client,
        uri: Url,
        token: String,
        user_id: i64,
        is_admin: bool,
        timeout: Duration,
        statistics_timeout: Duration,
    ) -> Self {
        Self {
            http,
            uri,
            token,
            user_id,
            is_admin,
            timeout,
            statistics_timeout,
            session_id: None,
            protocol_version: "2025-03-26".to_owned(),
            next_id: 0,
        }
    }

    pub(crate) async fn initialize(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<(), AssistantError> {
        let params = json!({
            "protocolVersion": self.protocol_version,
            "capabilities": {},
            "clientInfo": { "name": "power-telegram-assistant", "version": "2.0" }
        });
        let initialized = self.send("initialize", params, cancel, false, None).await?;
        if let Some(version) = initialized.get("protocolVersion").and_then(Value::as_str) {
            self.protocol_version = version.to_owned();
        }
        let _ = self
            .send("notifications/initialized", json!({}), cancel, true, None)
            .await?;
        Ok(())
    }

    pub(crate) async fn list_tools(
        &mut self,
        admin: bool,
        cancel: &CancellationToken,
    ) -> Result<HashMap<String, Value>, AssistantError> {
        let mut tools = HashMap::new();
        let mut cursor: Option<String> = None;
        for _page in 0..4 {
            let params = match &cursor {
                None => json!({}),
                Some(c) => json!({ "cursor": c }),
            };
            let result = self.send("tools/list", params, cancel, false, None).await?;
            let available = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or(AssistantError::Protocol)?;
            for tool in available {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !PERSONAL_TOOLS.contains(name) && !(admin && ADMIN_TOOLS.contains(name)) {
                    continue;
                }
                let schema = tool
                    .get("inputSchema")
                    .filter(|v| v.is_object())
                    .ok_or(AssistantError::Protocol)?;
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or(name);
                tools.insert(
                    name.to_owned(),
                    json!({
                        "type": "function",
                        "function": {
                            "name": name,
                            "description": description,
                            "parameters": schema.clone(),
                            "strict": false
                        }
                    }),
                );
            }
            match result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                None => return Ok(tools),
                Some(next) => cursor = Some(next.to_owned()),
            }
        }
        Err(AssistantError::Protocol)
    }

    pub(crate) async fn call(
        &mut self,
        name: &str,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, AssistantError> {
        let req_timeout = if is_scoped_building_statistics(name, arguments) {
            Some(self.statistics_timeout)
        } else {
            None
        };
        self.send(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            cancel,
            false,
            req_timeout,
        )
        .await
    }

    /// Best-effort Streamable HTTP `DELETE` teardown so the server does not hold idle sessions.
    pub(crate) async fn close(&mut self) {
        let Some(session_id) = self.session_id.take() else {
            return;
        };
        let Ok((context, signature)) = create_principal_headers(
            &self.token,
            self.user_id,
            self.is_admin,
            Utc::now().timestamp(),
        ) else {
            return;
        };
        let req = self
            .http
            .delete(self.uri.clone())
            .header(USER_AGENT, MCP_USER_AGENT)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header("X-Power-Context", context)
            .header("X-Power-Signature", signature)
            .header("MCP-Protocol-Version", &self.protocol_version)
            .header("Mcp-Session-Id", session_id);
        let _ = tokio::time::timeout(Duration::from_secs(2), req.send()).await;
    }

    async fn send(
        &mut self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
        notification: bool,
        request_timeout: Option<Duration>,
    ) -> Result<Value, AssistantError> {
        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }
        let budget = request_timeout.unwrap_or(self.timeout);
        let issued = Utc::now().timestamp();
        let (context, signature) =
            create_principal_headers(&self.token, self.user_id, self.is_admin, issued)?;
        self.next_id += 1;
        let id = self.next_id;

        let mut payload = Map::new();
        payload.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        payload.insert("method".to_owned(), Value::String(method.to_owned()));
        payload.insert("params".to_owned(), params);
        if !notification {
            payload.insert("id".to_owned(), Value::Number(id.into()));
        }
        let body_bytes =
            serde_json::to_vec(&Value::Object(payload)).map_err(|_| AssistantError::Protocol)?;

        let mut req = self
            .http
            .post(self.uri.clone())
            .header(USER_AGENT, MCP_USER_AGENT)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header("X-Power-Context", context)
            .header("X-Power-Signature", signature)
            .header("MCP-Protocol-Version", &self.protocol_version)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes);
        if let Some(ref sid) = self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }

        let fut = async {
            let response = req.send().await.map_err(|_| AssistantError::Protocol)?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(AssistantError::McpAccessDenied);
            }
            if !status.is_success() {
                return Err(AssistantError::Protocol);
            }
            let session_hdr = response
                .headers()
                .get("Mcp-Session-Id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if notification {
                return Ok((session_hdr, Value::Null));
            }
            let is_sse = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|ct| ct.split(';').next())
                .is_some_and(|mt| mt.trim().eq_ignore_ascii_case("text/event-stream"));

            let message = if is_sse {
                read_sse_message(response, id).await?
            } else {
                let bytes = read_bounded_bytes(response, MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|_| AssistantError::Protocol)?;
                serde_json::from_slice::<Value>(&bytes).map_err(|_| AssistantError::Protocol)?
            };

            let matched_id = message
                .get("id")
                .and_then(Value::as_i64)
                .ok_or(AssistantError::Protocol)?;
            if matched_id != id || message.get("error").is_some() {
                return Err(AssistantError::Protocol);
            }
            let result = message
                .get("result")
                .cloned()
                .ok_or(AssistantError::Protocol)?;
            Ok((session_hdr, result))
        };

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AssistantError::Cancelled),
            res = tokio::time::timeout(budget, fut) => res,
        };

        let (session_hdr, result) = match outcome {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(AssistantError::Protocol),
        };
        if let Some(sid) = session_hdr {
            self.session_id = Some(sid);
        }
        Ok(result)
    }
}

async fn read_sse_message(
    mut response: reqwest::Response,
    expected_id: i64,
) -> Result<Value, AssistantError> {
    if let Some(len) = response.content_length() {
        if len > MAX_RESPONSE_BYTES as u64 {
            return Err(AssistantError::Protocol);
        }
    }
    let mut total_bytes: usize = 0;
    let mut line_buf: Vec<u8> = Vec::new();
    let mut event_data = String::new();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AssistantError::Protocol)?
    {
        total_bytes = total_bytes
            .checked_add(chunk.len())
            .ok_or(AssistantError::Protocol)?;
        if total_bytes > MAX_RESPONSE_BYTES {
            return Err(AssistantError::Protocol);
        }

        for &byte in chunk.as_ref() {
            if byte == b'\n' {
                if line_buf.last() == Some(&b'\r') {
                    line_buf.pop();
                }
                let line = std::str::from_utf8(&line_buf).map_err(|_| AssistantError::Protocol)?;
                if let Some(rest) = line.strip_prefix("data:") {
                    event_data.push_str(rest.trim_start());
                    event_data.push('\n');
                } else if line.is_empty() && !event_data.is_empty() {
                    let message: Value =
                        serde_json::from_str(&event_data).map_err(|_| AssistantError::Protocol)?;
                    event_data.clear();
                    if message.get("id").and_then(Value::as_i64) == Some(expected_id) {
                        return Ok(message);
                    }
                }
                line_buf.clear();
            } else {
                line_buf.push(byte);
            }
        }
    }

    // Handle final event if stream terminated without trailing blank line after final line.
    if !line_buf.is_empty() {
        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }
        let line = std::str::from_utf8(&line_buf).map_err(|_| AssistantError::Protocol)?;
        if let Some(rest) = line.strip_prefix("data:") {
            event_data.push_str(rest.trim_start());
            event_data.push('\n');
        }
    }
    if !event_data.is_empty() {
        let message: Value =
            serde_json::from_str(&event_data).map_err(|_| AssistantError::Protocol)?;
        if message.get("id").and_then(Value::as_i64) == Some(expected_id) {
            return Ok(message);
        }
    }

    Err(AssistantError::Protocol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_context_matches_independent_python_golden_vector() {
        let (context, signature) =
            create_principal_headers("power_mcp_test_vector", 123, false, 1_770_000_000).unwrap();
        assert_eq!(
            "eyJ2IjoxLCJ0ZWxlZ3JhbV9pZCI6MTIzLCJyb2xlIjoidXNlciIsImlhdCI6MTc3MDAwMDAwMCwiZXhwIjoxNzcwMDAwMTIwfQ",
            context
        );
        assert_eq!("mm-C91ihiuLl037K83Ua46N22sCvXBdF5Qxd8d8CnEE", signature);
    }

    #[test]
    fn scoped_building_statistics_detection() {
        assert!(is_scoped_building_statistics(
            "source_building_stats",
            &json!({ "source_id": "dtek-kyiv" })
        ));
        for args in [
            json!({}),
            json!({ "source_id": null }),
            json!({ "source_id": "" }),
            json!({ "source_id": "  " }),
            json!({ "source_id": "all" }),
            json!({ "source_id": "*" }),
            json!({ "source_id": 123 }),
        ] {
            assert!(!is_scoped_building_statistics(
                "source_building_stats",
                &args
            ));
        }
        assert!(!is_scoped_building_statistics(
            "list_sources",
            &json!({ "source_id": "dtek-kyiv" })
        ));
    }
}
