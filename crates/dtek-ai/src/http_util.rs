//! Shared bounded streaming HTTP utilities and JSON depth checks.

use reqwest::redirect::Policy;
use url::Url;

use crate::error::AssistantError;

/// Errors returned by bounded HTTP body reads.
#[derive(Debug)]
pub(crate) enum BoundedReadError {
    TooLarge,
    Transport,
}

/// Reads an HTTP response body incrementally while enforcing `max_bytes` BEFORE buffering.
pub(crate) async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(BoundedReadError::TooLarge);
        }
    }
    let initial_cap = response
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes).min(64 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| BoundedReadError::Transport)?
    {
        let Some(next_len) = buf.len().checked_add(chunk.len()) else {
            return Err(BoundedReadError::TooLarge);
        };
        if next_len > max_bytes {
            return Err(BoundedReadError::TooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Builds a direct `reqwest::Client` that bypasses `ProviderProxy` and disables redirects.
pub(crate) fn build_direct_http_client() -> Result<reqwest::Client, AssistantError> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .map_err(|e| AssistantError::HttpClient(e.to_string()))
}

/// Validates an absolute `https://` endpoint without userinfo or fragment.
pub(crate) fn validate_https_endpoint(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url)
}

/// Test-only helper allowing `http://127.0.0.1:<port>/...` for `wiremock` servers while
/// still rejecting userinfo, fragments, and non-loopback HTTP hosts.
#[cfg(test)]
pub(crate) fn validate_endpoint_with_test_flag(
    raw: &str,
    allow_http_loopback: bool,
) -> Option<Url> {
    if !allow_http_loopback {
        return validate_https_endpoint(raw);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return None;
    }
    if url.scheme() == "https" {
        return Some(url);
    }
    if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") {
        return Some(url);
    }
    None
}

/// Linear O(n), O(1)-stack pre-parse JSON nesting depth guard.
/// Counts `{` and `[` nesting outside JSON string literals BEFORE invoking `serde_json`,
/// preventing stack overflow on hostile deeply nested payloads.
pub(crate) fn check_json_bytes_depth(bytes: &[u8], max_depth: usize) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_bytes_depth_checks_nesting_and_ignores_brackets_inside_strings() {
        assert!(check_json_bytes_depth(br#"{"a":[1,{"b":2}]}"#, 3));
        assert!(!check_json_bytes_depth(br#"{"a":[1,{"b":2}]}"#, 2));
        // Brackets and escaped quotes inside strings must not count toward nesting depth.
        assert!(check_json_bytes_depth(
            br#"{"html":"\"[[[[[[[[[[[[[[{{{{{{{{{{{{\"}"#,
            1
        ));
        // Hostile 100k-deep nesting rejected instantaneously in O(n)/O(1) stack.
        let bomb = vec![b'['; 100_000];
        assert!(!check_json_bytes_depth(&bomb, 32));
    }
}
