use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value};

const PROBLEM_JSON_CONTENT_TYPE: &str = "application/problem+json";

/// Builds an RFC 7807 `application/problem+json` response matching ASP.NET Core `Results.Problem`.
pub fn problem_response(
    status: StatusCode,
    title: Option<&str>,
    detail: impl Into<String>,
    extensions: Option<Map<String, Value>>,
    retry_after_seconds: Option<u64>,
) -> Response {
    let mut body = Map::new();
    let resolved_title = title.unwrap_or_else(|| status.canonical_reason().unwrap_or("Error"));
    body.insert(
        "title".to_string(),
        Value::String(resolved_title.to_string()),
    );
    body.insert("status".to_string(), Value::from(status.as_u16()));
    body.insert("detail".to_string(), Value::String(detail.into()));
    if let Some(exts) = extensions {
        for (k, v) in exts {
            body.insert(k, v);
        }
    }

    let payload = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| {
        br#"{"title":"Error","status":500,"detail":"Internal error."}"#.to_vec()
    });

    let mut response = (status, payload).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(PROBLEM_JSON_CONTENT_TYPE),
    );
    if let Some(secs) = retry_after_seconds {
        let clamped = secs.max(1);
        if let Ok(val) = HeaderValue::from_str(&clamped.to_string()) {
            response.headers_mut().insert(RETRY_AFTER, val);
        }
    }
    response
}

/// 503 RFC 7807 response for `DtekSourceUnavailableException`.
pub fn dtek_source_unavailable(retry_after_seconds: u64) -> Response {
    problem_response(
        StatusCode::SERVICE_UNAVAILABLE,
        Some("Джерело тимчасово недоступне"),
        "⏳ Джерело поки не надає дані. Спробуйте пізніше.",
        None,
        Some(retry_after_seconds.max(1)),
    )
}

/// 503 RFC 7807 response for `DataApiAddressUnavailableException` with `code` extension.
pub fn data_api_unavailable(code: &str, retry_after_seconds: u64) -> Response {
    let mut exts = Map::new();
    exts.insert("code".to_string(), Value::String(code.to_string()));
    problem_response(
        StatusCode::SERVICE_UNAVAILABLE,
        Some("Дані тимчасово недоступні"),
        "Дані ще завантажуються або сервіс тимчасово недоступний. Спробуйте пізніше.",
        Some(exts),
        Some(retry_after_seconds.max(1)),
    )
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
}

#[derive(Serialize)]
struct ErrorCodeBody<'a> {
    error: &'a str,
    code: &'a str,
}

/// Standard JSON error response `{ "error": "..." }`.
pub fn json_error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::to_vec(&ErrorBody { error: message })
        .unwrap_or_else(|_| br#"{"error":"Internal error."}"#.to_vec());
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

/// Standard JSON error response `{ "error": "...", "code": "..." }` preserving exact field order.
pub fn json_error_with_code(status: StatusCode, message: &str, code: &str) -> Response {
    let body = serde_json::to_vec(&ErrorCodeBody {
        error: message,
        code,
    })
    .unwrap_or_else(|_| br#"{"error":"Internal error."}"#.to_vec());
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn data_api_unavailable_returns_rfc7807_with_retry_after_and_code() {
        let resp = data_api_unavailable("collection_pending", 30);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/problem+json"
        );
        assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "30");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["code"], "collection_pending");
        assert_eq!(json["status"], 503);
        assert_eq!(json["title"], "Дані тимчасово недоступні");
    }

    #[tokio::test]
    async fn dtek_source_unavailable_clamps_retry_after_to_at_least_one() {
        let resp = dtek_source_unavailable(0);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "1");
    }
}
