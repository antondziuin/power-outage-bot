use std::sync::LazyLock;
use std::time::Instant;

use chrono::Utc;
use http::HeaderMap;
use regex::Regex;
use url::Url;

/// Maximum logged body length in characters after redaction.
pub const MAX_BODY_LENGTH: usize = 50_000;
/// Placeholder emitted instead of Telegram API request/response bodies.
pub const PRIVATE_TELEGRAM_BODY: &str = "<omitted for Telegram privacy>";

static TELEGRAM_BOT_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)/bot[^/?#\s*]+/").ok());

static TELEGRAM_BOT_TOKEN_BARE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)/bot[0-9]+:[^/?#\s*]+").ok());

static DATA_API_SERVICE_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"dtek_service_[A-Za-z0-9_-]+").ok());

static TELEGRAM_LAUNCH_TOKEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)v1(?:\.|%2e|\\u002e)[A-Za-z0-9_-]+(?:\.|%2e|\\u002e)[A-Za-z0-9_-]+").ok()
});

/// Optional HTTP audit logger mirroring C# `RequestResponseLoggingHandler`.
///
/// Security invariants:
/// - Redacts `/bot<token>/` and `v1.<payload>.<sig>` launch tokens (including `%2e` and `\u002e`
///   encoded dot separators) BEFORE truncating to 50,000 characters.
/// - Redacts credential headers (`Authorization`, `X-Telegram-Init-Data`, `X-Telegram-Launch`,
///   `X-Power-Context`, `X-Power-Signature`, `X-Template-Assistant-Token`,
///   `X-Template-Editor-Token`, `X-Template-Editor-Grant`).
/// - Suppresses request/response bodies completely for `api.telegram.org` (with or without
///   trailing DNS dot, case-insensitive) without inspecting or buffering them.
/// - On transport failures, logs only the method, sanitized URI, elapsed ms, and failure type
///   (never the error message or inner causes).
#[derive(Debug, Clone, Copy)]
pub struct RequestResponseAuditLogger {
    enabled: bool,
}

/// Metadata for [`RequestResponseAuditLogger::log_response`].
#[derive(Debug, Clone, Copy)]
pub struct AuditResponseMeta<'a> {
    pub method: &'a str,
    pub uri: &'a str,
    pub status_code: u16,
    pub started: Instant,
}

impl RequestResponseAuditLogger {
    pub const fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    pub const fn enabled() -> Self {
        Self { enabled: true }
    }

    pub const fn disabled() -> Self {
        Self { enabled: false }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` when request/response bodies must be omitted for Telegram privacy.
    pub fn should_suppress_body(uri: &str) -> bool {
        if TELEGRAM_BOT_TOKEN_RE
            .as_ref()
            .is_some_and(|re| re.is_match(uri))
            || TELEGRAM_BOT_TOKEN_BARE_RE
                .as_ref()
                .is_some_and(|re| re.is_match(uri))
        {
            return true;
        }
        let Ok(parsed) = Url::parse(uri) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        host.trim_end_matches('.')
            .eq_ignore_ascii_case("api.telegram.org")
    }

    /// Returns `true` when an HTTP header carries credentials or signed user context.
    pub fn is_credential_header(name: &str) -> bool {
        name.eq_ignore_ascii_case("Authorization")
            || name.eq_ignore_ascii_case("Proxy-Authorization")
            || name.eq_ignore_ascii_case("Cookie")
            || name.eq_ignore_ascii_case("Set-Cookie")
            || name.eq_ignore_ascii_case("X-Api-Key")
            || name.eq_ignore_ascii_case("X-Telegram-Init-Data")
            || name.eq_ignore_ascii_case("X-Telegram-Launch")
            || name.eq_ignore_ascii_case("X-Power-Context")
            || name.eq_ignore_ascii_case("X-Power-Signature")
            || name.eq_ignore_ascii_case("X-Template-Assistant-Token")
            || name.eq_ignore_ascii_case("X-Template-Editor-Token")
            || name.eq_ignore_ascii_case("X-Template-Editor-Grant")
    }

    /// Redacts bot tokens, Data API service tokens, and launch tokens BEFORE truncating to `MAX_BODY_LENGTH`.
    pub fn trim_and_redact(value: Option<&str>) -> String {
        let Some(raw) = value else {
            return String::new();
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::new();
        }

        let after_bot = match TELEGRAM_BOT_TOKEN_RE.as_ref() {
            Some(re) => re.replace_all(trimmed, "/bot***/").into_owned(),
            None => trimmed.to_owned(),
        };
        let after_bare_bot = match TELEGRAM_BOT_TOKEN_BARE_RE.as_ref() {
            Some(re) => re.replace_all(&after_bot, "/bot***").into_owned(),
            None => after_bot,
        };
        let after_service = match DATA_API_SERVICE_TOKEN_RE.as_ref() {
            Some(re) => re
                .replace_all(&after_bare_bot, "dtek_service_***")
                .into_owned(),
            None => after_bare_bot,
        };
        let normalized = match TELEGRAM_LAUNCH_TOKEN_RE.as_ref() {
            Some(re) => re.replace_all(&after_service, "***").into_owned(),
            None => after_service,
        };

        let mut chars = normalized.chars();
        let mut prefix = String::new();
        for _ in 0..MAX_BODY_LENGTH {
            match chars.next() {
                Some(ch) => prefix.push(ch),
                None => return normalized,
            }
        }
        if chars.next().is_some() {
            prefix.push_str("...");
            prefix
        } else {
            normalized
        }
    }

    pub fn sanitize_uri(uri: Option<&str>) -> String {
        let Some(raw) = uri else {
            return String::new();
        };
        let trimmed = raw.trim();
        if let Ok(mut parsed) = Url::parse(trimmed) {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                let _ = parsed.set_username("***");
                let _ = parsed.set_password(None);
                return Self::trim_and_redact(Some(parsed.as_str()));
            }
        }
        Self::trim_and_redact(Some(trimmed))
    }

    /// Formats HTTP headers with credential values replaced by `***` and other values redacted/trimmed.
    pub fn format_headers(headers: &HeaderMap) -> String {
        if headers.is_empty() {
            return String::new();
        }
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (name, value) in headers {
            let key = name.as_str();
            let val = value.to_str().unwrap_or("<binary>");
            if let Some((_, values)) = grouped
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            {
                values.push(val.to_owned());
            } else {
                grouped.push((key.to_owned(), vec![val.to_owned()]));
            }
        }

        grouped
            .into_iter()
            .map(|(key, values)| {
                let formatted = if Self::is_credential_header(&key) {
                    "***".to_owned()
                } else {
                    values
                        .iter()
                        .map(|v| Self::trim_and_redact(Some(v)))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                format!("{key}={formatted}")
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Formats the HTTP request audit line without reading the body when `should_suppress_body(uri)`.
    pub fn format_request_entry<'a, F>(
        method: &str,
        uri: &str,
        headers: &HeaderMap,
        content_headers: Option<&HeaderMap>,
        read_body: F,
    ) -> String
    where
        F: FnOnce() -> Option<&'a str>,
    {
        let started_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let request_uri = Self::sanitize_uri(Some(uri));
        let req_headers = Self::format_headers(headers);
        let req_content_headers = content_headers
            .map(Self::format_headers)
            .unwrap_or_default();
        let body = if Self::should_suppress_body(uri) {
            PRIVATE_TELEGRAM_BODY.to_owned()
        } else {
            Self::trim_and_redact(read_body())
        };
        format!(
            "HTTP Request {method} {request_uri}. StartedAtUtc={started_at}, Headers={req_headers}, ContentHeaders={req_content_headers}, Body={body}"
        )
    }

    /// Formats the HTTP response audit line without reading the body when `should_suppress_body(uri)`.
    pub fn format_response_entry<'a, F>(
        method: &str,
        uri: &str,
        status_code: u16,
        elapsed_ms: u128,
        headers: &HeaderMap,
        content_headers: Option<&HeaderMap>,
        read_body: F,
    ) -> String
    where
        F: FnOnce() -> Option<&'a str>,
    {
        let request_uri = Self::sanitize_uri(Some(uri));
        let resp_headers = Self::format_headers(headers);
        let resp_content_headers = content_headers
            .map(Self::format_headers)
            .unwrap_or_default();
        let body = if Self::should_suppress_body(uri) {
            PRIVATE_TELEGRAM_BODY.to_owned()
        } else {
            Self::trim_and_redact(read_body())
        };
        format!(
            "HTTP Response {method} {request_uri}. StatusCode={status_code}, ElapsedMs={elapsed_ms}, Headers={resp_headers}, ContentHeaders={resp_content_headers}, Body={body}"
        )
    }

    pub fn format_canceled_entry(method: &str, uri: &str, elapsed_ms: u128) -> String {
        let request_uri = Self::sanitize_uri(Some(uri));
        format!("HTTP Request canceled {method} {request_uri}. ElapsedMs={elapsed_ms}")
    }

    pub fn format_failure_entry(
        method: &str,
        uri: &str,
        elapsed_ms: u128,
        failure_type: &str,
    ) -> String {
        let request_uri = Self::sanitize_uri(Some(uri));
        format!(
            "HTTP Request failed {method} {request_uri}. ElapsedMs={elapsed_ms}, FailureType={failure_type}"
        )
    }

    pub fn log_request<'a, F>(
        &self,
        method: &str,
        uri: &str,
        headers: &HeaderMap,
        content_headers: Option<&HeaderMap>,
        read_body: F,
    ) -> Instant
    where
        F: FnOnce() -> Option<&'a str>,
    {
        let started = Instant::now();
        if self.enabled {
            let entry =
                Self::format_request_entry(method, uri, headers, content_headers, read_body);
            tracing::info!(target: "RequestResponseAudit.Http", "{entry}");
        }
        started
    }

    pub fn log_response<'a, F>(
        &self,
        meta: AuditResponseMeta<'_>,
        headers: &HeaderMap,
        content_headers: Option<&HeaderMap>,
        read_body: F,
    ) where
        F: FnOnce() -> Option<&'a str>,
    {
        if self.enabled {
            let entry = Self::format_response_entry(
                meta.method,
                meta.uri,
                meta.status_code,
                meta.started.elapsed().as_millis(),
                headers,
                content_headers,
                read_body,
            );
            tracing::info!(target: "RequestResponseAudit.Http", "{entry}");
        }
    }

    pub fn log_canceled(&self, method: &str, uri: &str, started: Instant) {
        if self.enabled {
            let entry = Self::format_canceled_entry(method, uri, started.elapsed().as_millis());
            tracing::info!(target: "RequestResponseAudit.Http", "{entry}");
        }
    }

    pub fn log_failure(&self, method: &str, uri: &str, started: Instant, failure_type: &str) {
        if self.enabled {
            let entry = Self::format_failure_entry(
                method,
                uri,
                started.elapsed().as_millis(),
                failure_type,
            );
            tracing::warn!(target: "RequestResponseAudit.Http", "{entry}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::{HeaderName, HeaderValue};

    const BOT_TOKEN: &str = "123456789:fixture-private-bot-token";
    const LAUNCH: &str = "v1.eyJ1Ijo0MiwicyI6InN1YnNjcmlwdGlvbiJ9.fixture_signature_123456789";
    const INIT_DATA: &str = "user=%7B%22id%22%3A42%7D&hash=fixture-private-init-signature";

    #[test]
    fn telegram_audit_never_reads_bodies_and_redacts_headers_and_tokens() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {BOT_TOKEN}")).unwrap(),
        );
        headers.insert(
            HeaderName::from_static("x-telegram-init-data"),
            HeaderValue::from_static(INIT_DATA),
        );
        headers.insert(
            HeaderName::from_static("x-telegram-launch"),
            HeaderValue::from_static(LAUNCH),
        );

        let mut body_read = false;
        let uri = format!("https://API.TELEGRAM.ORG./bot{BOT_TOKEN}/sendMessage");
        let entry =
            RequestResponseAuditLogger::format_request_entry("POST", &uri, &headers, None, || {
                body_read = true;
                Some("PRIVATE_PROMPT")
            });

        assert!(!body_read);
        assert!(entry.contains(PRIVATE_TELEGRAM_BODY));
        assert!(entry.contains("authorization=***"));
        assert!(entry.contains("x-telegram-init-data=***"));
        assert!(entry.contains("x-telegram-launch=***"));
        assert!(!entry.contains(BOT_TOKEN));
        assert!(!entry.contains(LAUNCH));
        assert!(!entry.contains(INIT_DATA));
        assert!(!entry.contains("PRIVATE_PROMPT"));
    }

    #[test]
    fn delegated_identity_headers_are_redacted_and_business_body_preserved() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-power-context"),
            HeaderValue::from_static("PRIVATE_SIGNED_CONTEXT"),
        );
        headers.insert(
            HeaderName::from_static("x-power-signature"),
            HeaderValue::from_static("PRIVATE_SIGNATURE"),
        );

        let entry = RequestResponseAuditLogger::format_response_entry(
            "POST",
            "https://mcp.example.invalid/mcp",
            200,
            12,
            &headers,
            None,
            || Some("ordinary business result"),
        );

        assert!(entry.contains("x-power-context=***"));
        assert!(entry.contains("x-power-signature=***"));
        assert!(!entry.contains("PRIVATE_SIGNED_CONTEXT"));
        assert!(!entry.contains("PRIVATE_SIGNATURE"));
        assert!(entry.contains("ordinary business result"));
    }

    #[test]
    fn redaction_happens_before_truncation_and_handles_escaped_separators() {
        let payload = format!("{}launch={LAUNCH}ordinary tail", "x".repeat(49_990));
        let redacted = RequestResponseAuditLogger::trim_and_redact(Some(&payload));
        assert!(!redacted.contains("v1."));
        assert!(!redacted.contains("eyJ1Ijo0MiwicyI6InN1YnNjcmlwdGlvbiJ9"));
        assert!(!redacted.contains("fixture_signature"));
        assert!(redacted.contains("***"));

        for encoded in [
            "v1%2Epayload%2Esignature",
            r"v1\u002epayload\u002esignature",
        ] {
            let result =
                RequestResponseAuditLogger::trim_and_redact(Some(&format!("ordinary {encoded}")));
            assert_eq!(result, "ordinary ***");
        }
    }

    #[test]
    fn failure_entry_never_leaks_bot_token() {
        let uri = format!("https://api.telegram.org/bot{BOT_TOKEN}/sendMessage#launch={LAUNCH}");
        let entry =
            RequestResponseAuditLogger::format_failure_entry("GET", &uri, 42, "HttpRequestError");
        assert!(entry.contains("HTTP Request failed"));
        assert!(!entry.contains(BOT_TOKEN));
        assert!(!entry.contains(LAUNCH));
        assert!(entry.contains("/bot***/"));
    }

    #[test]
    fn custom_telegram_base_bare_tokens_service_tokens_and_userinfo_are_redacted() {
        let custom_tg = format!("http://127.0.0.1:8081/bot{BOT_TOKEN}/sendMessage");
        let mut body_read = false;
        let entry = RequestResponseAuditLogger::format_request_entry(
            "POST",
            &custom_tg,
            &HeaderMap::new(),
            None,
            || {
                body_read = true;
                Some("PRIVATE_TELEGRAM_MESSAGE")
            },
        );
        assert!(!body_read);
        assert!(entry.contains(PRIVATE_TELEGRAM_BODY));
        assert!(!entry.contains(BOT_TOKEN));

        let bare = RequestResponseAuditLogger::sanitize_uri(Some(&format!(
            "https://proxy.example/bot{BOT_TOKEN}?foo=1"
        )));
        assert!(!bare.contains(BOT_TOKEN));
        assert!(bare.contains("/bot***?foo=1"));

        let userinfo = RequestResponseAuditLogger::sanitize_uri(Some(
            "http://proxyuser:proxypass@127.0.0.1:8080/path",
        ));
        assert!(!userinfo.contains("proxyuser"));
        assert!(!userinfo.contains("proxypass"));

        let service_body = RequestResponseAuditLogger::trim_and_redact(Some(
            "Bearer dtek_service_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopq",
        ));
        assert_eq!(service_body, "Bearer dtek_service_***");
        assert!(RequestResponseAuditLogger::is_credential_header(
            "Proxy-Authorization"
        ));
        assert!(RequestResponseAuditLogger::is_credential_header("Cookie"));
        assert!(RequestResponseAuditLogger::is_credential_header(
            "Set-Cookie"
        ));
        assert!(RequestResponseAuditLogger::is_credential_header("X-Api-Key"));
    }
}
