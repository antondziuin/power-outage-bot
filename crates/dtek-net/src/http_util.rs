use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::HeaderMap;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Error returned while reading an HTTP response with a strict byte cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedReadError {
    TooLarge,
    Canceled,
    Timeout,
    Transport,
}

/// Reads an HTTP response body while enforcing an exact `max_bytes` streaming cap
/// before allocating or buffering the full response.
pub async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> Result<Vec<u8>, BoundedReadError> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(BoundedReadError::TooLarge);
        }
    }

    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(8192, |len| len.min(max_bytes).min(65536));
    let mut buf = Vec::with_capacity(initial_cap);

    loop {
        if cancel.is_cancelled() {
            return Err(BoundedReadError::Canceled);
        }

        let next_chunk = match deadline {
            Some(dl) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(BoundedReadError::Canceled),
                    _ = tokio::time::sleep_until(dl) => return Err(BoundedReadError::Timeout),
                    res = response.chunk() => res,
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(BoundedReadError::Canceled),
                    res = response.chunk() => res,
                }
            }
        };

        match next_chunk {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(BoundedReadError::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(buf),
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(BoundedReadError::Canceled);
                }
                if err.is_timeout() {
                    return Err(BoundedReadError::Timeout);
                }
                return Err(BoundedReadError::Transport);
            }
        }
    }
}

/// Verifies JSON structural nesting depth in O(n) time and O(1) stack space before parsing.
/// Matches `System.Text.Json`'s `MaxDepth` semantics where the root container is at depth 1.
pub fn check_json_max_depth(bytes: &[u8], max_depth: usize) -> bool {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;

    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }

        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    true
}

/// Parses JSON from UTF-8 bytes after verifying structural nesting depth <= `max_depth`.
pub fn parse_json_bounded(bytes: &[u8], max_depth: usize) -> Option<Value> {
    if !check_json_max_depth(bytes, max_depth) {
        return None;
    }
    serde_json::from_slice::<Value>(bytes).ok()
}

/// Parses an HTTP `Retry-After` header (delta-seconds or IMF-fixdate HTTP-date).
/// Returns `Some(Duration::ZERO)` for a valid `"0"` or past HTTP-date, and `None` if missing or invalid.
pub fn parse_retry_after_headers(headers: &HeaderMap, now_utc: DateTime<Utc>) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after_str(raw, now_utc)
}

/// Parses a `Retry-After` header string value into a `Duration`.
pub fn parse_retry_after_str(raw: &str, now_utc: DateTime<Utc>) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(seconds) = trimmed.parse::<u64>() {
            return Some(Duration::from_secs(seconds));
        }
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        let delta = dt.with_timezone(&Utc) - now_utc;
        if delta.num_nanoseconds().unwrap_or(0) <= 0 {
            return Some(Duration::ZERO);
        }
        return delta.to_std().ok();
    }
    None
}

/// Encodes query parameters using RFC 3986 percent-encoding matching C# `Uri.EscapeDataString`.
pub fn encode_uri_component(value: &str) -> String {
    const RFC3986_UNRESERVED: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    percent_encoding::utf8_percent_encode(value, RFC3986_UNRESERVED).to_string()
}

/// Joins `(key, value)` pairs into a `k1=v1&k2=v2` query string using `encode_uri_component`.
pub fn build_query_string<'a, I>(pairs: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut out = String::new();
    for (idx, (k, v)) in pairs.into_iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&encode_uri_component(k));
        out.push('=');
        out.push_str(&encode_uri_component(v));
    }
    out
}

/// Computes uppercase SHA-256 hex digest matching C# `Convert.ToHexString(SHA256.HashData(...))`.
pub fn sha256_upper_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    hex::encode_upper(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_max_depth_rejects_excessive_nesting() {
        assert!(check_json_max_depth(b"{\"a\":[1,2]}", 2));
        assert!(!check_json_max_depth(b"{\"a\":[1,2]}", 1));
        assert!(check_json_max_depth(b"{\"a\":\"[[[[[[\"}", 1));
    }

    #[test]
    fn retry_after_parses_seconds_and_http_date() {
        let now = DateTime::parse_from_rfc3339("2026-10-21T16:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_retry_after_str("17", now),
            Some(Duration::from_secs(17))
        );
        assert_eq!(parse_retry_after_str("0", now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after_str("invalid", now), None);
        assert_eq!(
            parse_retry_after_str("Wed, 21 Oct 2026 16:00:17 GMT", now),
            Some(Duration::from_secs(17))
        );
        assert_eq!(
            parse_retry_after_str("Wed, 21 Oct 2026 15:59:00 GMT", now),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn encode_uri_component_matches_csharp_escape_data_string() {
        assert_eq!(
            encode_uri_component("вул. Здолбунівська /?=&"),
            "%D0%B2%D1%83%D0%BB.%20%D0%97%D0%B4%D0%BE%D0%BB%D0%B1%D1%83%D0%BD%D1%96%D0%B2%D1%81%D1%8C%D0%BA%D0%B0%20%2F%3F%3D%26"
        );
    }
}
