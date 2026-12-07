use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use percent_encoding::percent_decode;

use crate::problem_details::json_error;

pub const MAX_QUERY_KEY_LEN: usize = 64;
pub const MAX_QUERY_VALUE_LEN: usize = 256;
pub const MAX_RAW_QUERY_BYTES: usize = 8192;
pub const MAX_QUERY_PAIRS: usize = 64;

/// Checks whether `path` starts with `/{api_prefix}` on a segment boundary (case-insensitive)
/// and returns the remaining suffix (either `""` or starting with `'/'`).
pub fn strip_api_prefix<'a>(path: &'a str, api_prefix: &str) -> Option<&'a str> {
    let trimmed = api_prefix.trim().trim_matches('/');
    let expected = format!("/{trimmed}");
    let head = path.get(..expected.len())?;
    if !head.eq_ignore_ascii_case(&expected) {
        return None;
    }
    let rest = path.get(expected.len()..)?;
    if rest.is_empty() || rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

/// Parses a URL query string into decoded `(key, value)` pairs preserving repeated keys,
/// matching ASP.NET Core `HttpRequest.Query`, capped at [`MAX_RAW_QUERY_BYTES`] and [`MAX_QUERY_PAIRS`].
pub fn parse_query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    let Some(raw) = query else {
        return Vec::new();
    };
    if raw.is_empty() || raw.len() > MAX_RAW_QUERY_BYTES {
        return Vec::new();
    }
    let mut pairs = Vec::new();
    for segment in raw.split('&') {
        if segment.is_empty() {
            continue;
        }
        if pairs.len() >= MAX_QUERY_PAIRS {
            break;
        }
        let (raw_k, raw_v) = match segment.split_once('=') {
            Some((k, v)) => (k, v),
            None => (segment, ""),
        };
        let key = decode_query_component(raw_k);
        let value = decode_query_component(raw_v);
        pairs.push((key, value));
    }
    pairs
}

/// Returns all values matching `name` (case-insensitive, matching ASP.NET Core `IQueryCollection`).
pub fn query_values(query: Option<&str>, name: &str) -> Vec<String> {
    parse_query_pairs(query)
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .collect()
}

/// Returns the value only if `name` appears exactly once in the query string,
/// streaming lazily without allocating pairs for unrelated segments.
pub fn single_query_value(query: Option<&str>, name: &str) -> Option<String> {
    let raw = query?;
    if raw.is_empty() || raw.len() > MAX_RAW_QUERY_BYTES {
        return None;
    }
    let mut non_empty_pairs = 0usize;
    let mut found: Option<String> = None;
    for segment in raw.split('&') {
        if segment.is_empty() {
            continue;
        }
        non_empty_pairs += 1;
        if non_empty_pairs > MAX_QUERY_PAIRS {
            return None;
        }
        let (raw_k, raw_v) = match segment.split_once('=') {
            Some((k, v)) => (k, v),
            None => (segment, ""),
        };
        if raw_k.len() > MAX_QUERY_KEY_LEN * 3 {
            continue;
        }
        let key = decode_query_component(raw_k);
        if key.eq_ignore_ascii_case(name) {
            if found.is_some() {
                return None;
            }
            found = Some(decode_query_component(raw_v));
        }
    }
    found
}

/// Returns whether `name` is present in the query string at least once (even with empty value),
/// streaming lazily without allocating a vector of all pairs.
pub fn has_query_key(query: Option<&str>, name: &str) -> bool {
    let Some(raw) = query else {
        return false;
    };
    if raw.is_empty() || raw.len() > MAX_RAW_QUERY_BYTES {
        return false;
    }
    let mut non_empty_pairs = 0usize;
    for segment in raw.split('&') {
        if segment.is_empty() {
            continue;
        }
        non_empty_pairs += 1;
        if non_empty_pairs > MAX_QUERY_PAIRS {
            return false;
        }
        let raw_k = match segment.split_once('=') {
            Some((k, _)) => k,
            None => segment,
        };
        if raw_k.len() > MAX_QUERY_KEY_LEN * 3 {
            continue;
        }
        if decode_query_component(raw_k).eq_ignore_ascii_case(name) {
            return true;
        }
    }
    false
}

fn decode_query_component(raw: &str) -> String {
    let replaced: Vec<u8> = raw
        .as_bytes()
        .iter()
        .map(|&b| if b == b'+' { b' ' } else { b })
        .collect();
    percent_decode(&replaced).decode_utf8_lossy().into_owned()
}

fn exceeds_raw_query_bounds(raw: Option<&str>) -> bool {
    let Some(q) = raw else {
        return false;
    };
    if q.len() > MAX_RAW_QUERY_BYTES {
        return true;
    }
    q.split('&').filter(|s| !s.is_empty()).take(MAX_QUERY_PAIRS + 1).count() > MAX_QUERY_PAIRS
}

/// Outermost O(1) guard dropping oversized query strings (`> 8 KiB` or `> 64` parameters)
/// on `/{apiPrefix}/*` before authentication or query decoding allocates memory.
pub async fn raw_query_dos_guard(api_prefix: String, request: Request, next: Next) -> Response {
    if strip_api_prefix(request.uri().path(), &api_prefix).is_some()
        && exceeds_raw_query_bounds(request.uri().query())
    {
        return json_error(StatusCode::BAD_REQUEST, "Запит задовгий.");
    }
    next.run(request).await
}

/// Middleware enforcing ASP.NET Core query-string length guard on `/{apiPrefix}/*`:
/// rejects any query key > 64 or value > 256 UTF-16 code units (or > 8 KiB / > 64 pairs)
/// with `400 { "error": "Запит задовгий." }`.
pub async fn query_length_guard(api_prefix: String, request: Request, next: Next) -> Response {
    if strip_api_prefix(request.uri().path(), &api_prefix).is_some() {
        let raw_query = request.uri().query();
        if exceeds_raw_query_bounds(raw_query) {
            return json_error(StatusCode::BAD_REQUEST, "Запит задовгий.");
        }
        let pairs = parse_query_pairs(raw_query);
        let too_long = pairs.iter().any(|(k, v)| {
            k.encode_utf16().count() > MAX_QUERY_KEY_LEN
                || v.encode_utf16().count() > MAX_QUERY_VALUE_LEN
        });
        if too_long {
            return json_error(StatusCode::BAD_REQUEST, "Запит задовгий.");
        }
    }
    next.run(request).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::middleware;
    use axum::routing::get;
    use axum::Router;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn strip_api_prefix_checks_segment_boundary() {
        assert_eq!(
            strip_api_prefix("/api-stage/regions", "api-stage"),
            Some("/regions")
        );
        assert_eq!(
            strip_api_prefix("/API-STAGE/health", "api-stage"),
            Some("/health")
        );
        assert_eq!(strip_api_prefix("/api-stage", "api-stage"), Some(""));
        assert_eq!(
            strip_api_prefix("/api-stage-other/regions", "api-stage"),
            None
        );
        assert_eq!(strip_api_prefix("/api/regions", "api-stage"), None);
    }

    #[tokio::test]
    async fn rejects_257_char_value_and_accepts_256_char_value() {
        let prefix = "api-stage".to_string();
        let app = Router::new()
            .route("/api-stage/regions", get(|| async { StatusCode::OK }))
            .route("/api-stage/houses", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn(move |req, next| {
                query_length_guard(prefix.clone(), req, next)
            }));

        let too_long_uri = format!("/api-stage/houses?regionId=kyiv&street={}", "a".repeat(257));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(too_long_uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("Запит задовгий"));

        let ok_uri = format!("/api-stage/regions?q={}", "a".repeat(256));
        let resp_ok = app
            .clone()
            .oneshot(Request::builder().uri(ok_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);

        // > 64 query parameters rejected in O(1) without allocating unbounded pairs.
        let many_pairs = (0..65)
            .map(|i| format!("k{i}=1"))
            .collect::<Vec<_>>()
            .join("&");
        let resp_many = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api-stage/regions?{many_pairs}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_many.status(), StatusCode::BAD_REQUEST);
    }
}
