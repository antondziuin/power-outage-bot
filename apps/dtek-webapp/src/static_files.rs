use std::path::PathBuf;

use axum::extract::Request;
use axum::http::header::{CACHE_CONTROL, EXPIRES, PRAGMA};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

use crate::query_guard::strip_api_prefix;

const NO_CACHE_VALUE: &str = "no-store, no-cache, must-revalidate, max-age=0, proxy-revalidate";

/// Shipped `wwwroot` HTML/JS/CSS entrypoints & bundles that receive strict no-store cache headers.
pub const NO_CACHE_STATIC_FILES: &[&str] = &[
    "index.html",
    "app.js",
    "telegram-request.js",
    "app.css",
    "post-settings.html",
    "post-settings.js",
    "post-settings.css",
    "template-editor.html",
    "template-editor.js",
    "template-editor.css",
    "schedule-template-core.js",
    "template-editor-transfer.js",
    "template-wizard.js",
    "template-wizard.css",
    "template-assistant.js",
    "template-assistant.css",
    "template-canvas-editor.js",
    "template-code-editor.js",
    "template-elements.js",
    "template-field-tags.js",
    "template-field-tags.css",
    "template-properties.js",
    "template-properties.css",
];

pub fn should_apply_no_cache_headers(file_name: &str) -> bool {
    NO_CACHE_STATIC_FILES
        .iter()
        .any(|candidate| file_name.eq_ignore_ascii_case(candidate))
}

pub fn apply_strict_no_cache_headers(headers: &mut axum::http::HeaderMap) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(NO_CACHE_VALUE));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(EXPIRES, HeaderValue::from_static("0"));
    headers.insert(
        HeaderName::from_static("surrogate-control"),
        HeaderValue::from_static("no-store"),
    );
}

/// Serves static files from `wwwroot/` with `ServeDir` + `index.html` SPA fallback and exact
/// no-store headers on the 16 listed files. Never falls back API paths to `index.html`.
pub async fn serve_static_or_spa(
    wwwroot_dir: PathBuf,
    api_prefix: String,
    request: Request,
) -> Response {
    let path = request.uri().path().to_string();
    // Never SPA-fallback API paths or /api-prefix.
    if path.eq_ignore_ascii_case("/api-prefix") || strip_api_prefix(&path, &api_prefix).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }

    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Keep the preview and the screenshot renderer on exactly the same layout code.
    if path == "/schedule-frames.js" {
        let mut response = (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/javascript; charset=utf-8",
            )],
            dtek_render::styles::SCHEDULE_FRAMES_JS,
        )
            .into_response();
        apply_strict_no_cache_headers(response.headers_mut());
        return response;
    }

    let index_path = wwwroot_dir.join("index.html");
    let decoded_path = percent_decode_str(&path).decode_utf8_lossy();
    let trimmed = decoded_path.trim_end_matches('/');
    let requested_file_name = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed.rsplit('/').next().unwrap_or("index.html")
    };

    // Match ASP.NET Core MapFallbackToFile("index.html") `{*path:nonfile}` constraint:
    // paths without a file extension fall back to index.html; missing files with extensions 404.
    let has_extension = !trimmed.is_empty() && requested_file_name.contains('.');

    let service = if has_extension {
        let dir_service = ServeDir::new(&wwwroot_dir).append_index_html_on_directories(true);
        match dir_service.oneshot(request).await {
            Ok(resp) => resp.into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    } else {
        let dir_service = ServeDir::new(&wwwroot_dir)
            .append_index_html_on_directories(true)
            .fallback(ServeFile::new(&index_path));
        match dir_service.oneshot(request).await {
            Ok(resp) => resp.into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };

    let mut response = service;
    // Match ASP.NET Core 10 empirical behavior (verified by golden replay cases):
    // direct static requests to the 16 listed files emit the 4 strict no-cache headers,
    // whereas `GET /` and extensionless SPA fallback via `MapFallbackToFile("index.html")`
    // serve `index.html` without `StaticFileOptions.OnPrepareResponse` headers.
    if response.status().is_success()
        && has_extension
        && should_apply_no_cache_headers(requested_file_name)
    {
        apply_strict_no_cache_headers(response.headers_mut());
    }
    response
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tempfile::TempDir;

    #[tokio::test]
    async fn applies_exact_no_cache_headers_to_listed_files_and_spa_fallback() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("index.html"),
            "<!doctype html><html></html>",
        )
        .unwrap();
        std::fs::write(tmp.path().join("app.js"), "console.log('hi');").unwrap();
        std::fs::write(
            tmp.path().join("template-canvas-editor.js"),
            "console.log('canvas');",
        )
        .unwrap();
        std::fs::write(tmp.path().join("favicon.ico"), [0u8, 1, 2]).unwrap();

        for uri in [
            "/index.html",
            "/app.js",
            "/app%2ejs",
            "/schedule-frames.js",
            "/template-canvas-editor.js",
        ] {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let resp = serve_static_or_spa(tmp.path().to_path_buf(), "api".into(), req).await;
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            assert_eq!(resp.headers().get(CACHE_CONTROL).unwrap(), NO_CACHE_VALUE);
            assert_eq!(resp.headers().get(PRAGMA).unwrap(), "no-cache");
            assert_eq!(resp.headers().get(EXPIRES).unwrap(), "0");
            assert_eq!(resp.headers().get("surrogate-control").unwrap(), "no-store");
        }

        // `/` and SPA fallback serve index.html matching MapFallbackToFile("index.html").
        for uri in ["/", "/settings/nested"] {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let resp = serve_static_or_spa(tmp.path().to_path_buf(), "api".into(), req).await;
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            assert!(resp.headers().get(CACHE_CONTROL).is_none());
        }

        // Non-listed static file does NOT receive no-store headers.
        let req_icon = Request::builder()
            .uri("/favicon.ico")
            .body(Body::empty())
            .unwrap();
        let resp_icon = serve_static_or_spa(tmp.path().to_path_buf(), "api".into(), req_icon).await;
        assert_eq!(resp_icon.status(), StatusCode::OK);
        assert!(resp_icon.headers().get(CACHE_CONTROL).is_none());

        // Missing file with extension returns 404.
        let req_missing = Request::builder()
            .uri("/missing.js")
            .body(Body::empty())
            .unwrap();
        let resp_missing =
            serve_static_or_spa(tmp.path().to_path_buf(), "api".into(), req_missing).await;
        assert_eq!(resp_missing.status(), StatusCode::NOT_FOUND);
    }
}
