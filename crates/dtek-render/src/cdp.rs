use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::{RenderError, Result};
use crate::pool::{BrowserBackend, PooledPage};

/// Strict Content-Security-Policy applied to custom and preset templates inside isolated browser contexts.
pub const CUSTOM_TEMPLATE_CSP: &str = "sandbox; default-src 'none'; script-src 'none'; \
style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; \
frame-src 'none'; object-src 'none'; worker-src 'none'; base-uri 'none'; form-action 'none'";

pub const CUSTOM_TEMPLATE_ORIGIN: &str = "https://schedule-template.invalid";
pub const MAX_CUSTOM_TEMPLATE_WIDTH: f64 = 2048.0;
pub const MAX_CUSTOM_TEMPLATE_HEIGHT: f64 = 4096.0;
pub const MAX_CUSTOM_TEMPLATE_PIXELS: f64 = 32.0 * 1024.0 * 1024.0;
pub const MAX_VIEWPORT_AUTO_EXPAND_HEIGHT: u32 = 4096;

pub const RENDER_READY_SCRIPT: &str = r#"(async () => {
  if (document.fonts) await document.fonts.ready;
  await Promise.all(Array.from(document.images, async image => {
    if (!image.complete) await new Promise((resolve, reject) => {
      image.addEventListener('load', resolve, {once:true});
      image.addEventListener('error', () => reject(new Error('Schedule icon failed to load')), {once:true});
    });
    if (!image.naturalWidth) throw new Error('Schedule icon is unavailable');
    if (image.decode) await image.decode();
  }));
  await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  return true;
})()"#;

pub const LAYOUT_READY_SCRIPT: &str =
    "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))";

pub const CUSTOM_DIMENSIONS_SCRIPT: &str = r#"(() => {
  const target = document.querySelector('[data-schedule-container]') || document.body;
  const box = target.getBoundingClientRect();
  return [box.left + window.scrollX, box.top + window.scrollY, box.width, box.height,
    Math.max(document.body.scrollWidth, document.documentElement.scrollWidth),
    Math.max(document.body.scrollHeight, document.documentElement.scrollHeight)];
})()"#;

/// Screenshot clip rectangle for `Page.captureScreenshot`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CaptureClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

/// Validates and constructs a custom template screenshot clip rectangle.
/// Enforces exact 2048×4096 CSS px and 32MP physical pixel caps.
/// Mirrors `DayTemplateRenderer.CreateCustomTemplateClip`.
pub fn create_custom_template_clip(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
) -> Result<CaptureClip> {
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || !scale.is_finite()
        || x < 0.0
        || y < 0.0
        || width <= 0.0
        || height <= 0.0
        || scale < 1.0
        || x > MAX_CUSTOM_TEMPLATE_WIDTH
        || y > MAX_CUSTOM_TEMPLATE_HEIGHT
    {
        return Err(RenderError::InvalidBounds(
            "Область власного графіка має бути видимою та мати додатні розміри.".to_owned(),
        ));
    }
    let left = x.floor();
    let top = y.floor();
    let capture_width = (x + width).ceil() - left;
    let capture_height = (y + height).ceil() - top;
    if capture_width > MAX_CUSTOM_TEMPLATE_WIDTH || capture_height > MAX_CUSTOM_TEMPLATE_HEIGHT {
        return Err(RenderError::InvalidBounds(
            "Розмір власного графіка перевищує 2048 × 4096 пікселів.".to_owned(),
        ));
    }
    let pixels = (capture_width * scale).ceil() * (capture_height * scale).ceil();
    if !pixels.is_finite() || pixels > MAX_CUSTOM_TEMPLATE_PIXELS {
        return Err(RenderError::InvalidBounds(
            "Зображення власного графіка перевищує 32 мегапікселі.".to_owned(),
        ));
    }
    Ok(CaptureClip {
        x: left,
        y: top,
        width: capture_width,
        height: capture_height,
        scale: 1.0,
    })
}

/// Validates the 6-element dimension array returned by [`CUSTOM_DIMENSIONS_SCRIPT`].
pub fn validate_custom_document_dimensions(dims: &[f64], scale: f64) -> Result<CaptureClip> {
    let [x, y, width, height, scroll_width, scroll_height] = *dims else {
        return Err(RenderError::InvalidBounds(
            "Розмір власного графіка перевищує 2048 × 4096 пікселів.".to_owned(),
        ));
    };
    if !scroll_width.is_finite()
        || !scroll_height.is_finite()
        || scroll_width > MAX_CUSTOM_TEMPLATE_WIDTH
        || scroll_height > MAX_CUSTOM_TEMPLATE_HEIGHT
    {
        return Err(RenderError::InvalidBounds(
            "Розмір власного графіка перевищує 2048 × 4096 пікселів.".to_owned(),
        ));
    }
    create_custom_template_clip(x, y, width, height, scale)
}

/// Parses `DevTools listening on ws://...` from a `chrome-headless-shell` stderr line.
#[must_use]
pub fn parse_devtools_ws_url(line: &str) -> Option<String> {
    const PREFIX: &str = "DevTools listening on ";
    let idx = line.find(PREFIX)?;
    let url = line.get(idx + PREFIX.len()..)?.trim();
    if url.starts_with("ws://") || url.starts_with("wss://") {
        Some(url.to_owned())
    } else {
        None
    }
}

/// Builds the exact `chrome-headless-shell` CLI arguments (explicitly omitting `--headless=new`).
#[must_use]
pub fn build_launch_args(user_data_dir: &Path) -> Vec<String> {
    vec![
        "--remote-debugging-port=0".to_owned(),
        "--remote-debugging-address=127.0.0.1".to_owned(),
        "--no-sandbox".to_owned(),
        "--disable-setuid-sandbox".to_owned(),
        "--disable-gpu".to_owned(),
        "--disable-gpu-compositing".to_owned(),
        "--disable-gpu-sandbox".to_owned(),
        "--disable-software-rasterizer".to_owned(),
        "--use-gl=swiftshader".to_owned(),
        "--use-angle=swiftshader".to_owned(),
        "--disable-background-networking".to_owned(),
        "--disable-extensions".to_owned(),
        "--disable-sync".to_owned(),
        "--disable-translate".to_owned(),
        "--metrics-recording-only".to_owned(),
        "--no-first-run".to_owned(),
        "--safebrowsing-disable-auto-update".to_owned(),
        "--mute-audio".to_owned(),
        "--hide-scrollbars".to_owned(),
        format!("--user-data-dir={}", user_data_dir.display()),
    ]
}

/// Normalizes schedule JSON via parse + serialize before injecting into JS.
pub fn normalize_schedule_json(raw_json: &str) -> Result<String> {
    let parsed: Value = serde_json::from_str(raw_json)?;
    Ok(serde_json::to_string(&parsed)?)
}

/// Builds the `Page.addScriptToEvaluateOnNewDocument` init script for built-in HTML templates.
/// Always assigns `window.__SCHEDULE_CHANGES__` (explicit `null` when absent) so pooled pages
/// never carry stale state.
pub fn build_builtin_init_script(
    normalized_json: &str,
    group_key: Option<&str>,
    changes_json: Option<&str>,
) -> Result<String> {
    let _: serde::de::IgnoredAny = serde_json::from_str(normalized_json)?;
    let mut script = String::with_capacity(normalized_json.len().saturating_add(128));
    script.push_str("window.__SCHEDULE__ = ");
    script.push_str(&escape_js_line_separators(normalized_json));
    script.push(';');
    if let Some(group) = group_key {
        let serialized_group = serde_json::to_string(group)?;
        script.push_str("window.__GPV_KEY__ = ");
        script.push_str(&escape_js_line_separators(&serialized_group));
        script.push(';');
    }
    script.push_str("window.__SCHEDULE_CHANGES__ = ");
    match changes_json {
        Some(json_str) if !json_str.is_empty() => {
            let _: serde::de::IgnoredAny = serde_json::from_str(json_str)?;
            script.push_str(&escape_js_line_separators(json_str));
        }
        _ => script.push_str("null"),
    }
    script.push(';');
    Ok(script)
}

fn escape_js_line_separators(input: &str) -> String {
    if !input.contains('\u{2028}') && !input.contains('\u{2029}') {
        return input.to_owned();
    }
    input
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Outgoing JSON-RPC command frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpCommand {
    pub id: u64,
    pub method: String,
    pub params: Value,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// CDP JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpProtocolError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<String>,
}

/// Event pushed by Chrome DevTools Protocol.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

/// Parsed incoming WebSocket JSON frame.
#[derive(Debug, Clone)]
pub enum CdpIncomingMessage {
    Response {
        id: u64,
        result: Option<Value>,
        error: Option<CdpProtocolError>,
    },
    Event(CdpEvent),
}

/// Parses an incoming raw CDP JSON text frame into either a RPC response or an event.
pub fn parse_cdp_message(raw: &str) -> Result<CdpIncomingMessage> {
    let val: Value = serde_json::from_str(raw)?;
    if let Some(id) = val.get("id").and_then(Value::as_u64) {
        let error = match val.get("error") {
            Some(err_val) if !err_val.is_null() => {
                Some(serde_json::from_value::<CdpProtocolError>(err_val.clone())?)
            }
            _ => None,
        };
        let result = val.get("result").cloned();
        Ok(CdpIncomingMessage::Response { id, result, error })
    } else if let Some(method) = val.get("method").and_then(Value::as_str) {
        let session_id = val
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let params = val.get("params").cloned().unwrap_or(Value::Null);
        Ok(CdpIncomingMessage::Event(CdpEvent {
            method: method.to_owned(),
            params,
            session_id,
        }))
    } else {
        Err(RenderError::Cdp(
            "Malformed CDP JSON frame: missing both 'id' and 'method'.".to_owned(),
        ))
    }
}

/// Decision for a paused request intercepted by `Fetch.enable` on a custom template page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomFetchDecision {
    FulfillMainDocument { request_id: String },
    FailRequest { request_id: String },
    Ignore,
}

/// Pure interception policy for custom/preset template pages:
/// fulfills ONLY the exact main-frame document URL and blocks EVERY other request.
#[must_use]
pub fn decide_custom_fetch(
    expected_url: &str,
    main_frame_id: Option<&str>,
    params: &Value,
) -> CustomFetchDecision {
    let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
        return CustomFetchDecision::Ignore;
    };
    let resource_type = params
        .get("resourceType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let request_url = params
        .get("request")
        .and_then(|r| r.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let frame_id = params.get("frameId").and_then(Value::as_str);

    let frame_matches = match (main_frame_id, frame_id) {
        (Some(expected), Some(actual)) if !expected.is_empty() => expected == actual,
        _ => false,
    };

    if resource_type == "Document" && frame_matches && request_url == expected_url {
        CustomFetchDecision::FulfillMainDocument {
            request_id: request_id.to_owned(),
        }
    } else {
        CustomFetchDecision::FailRequest {
            request_id: request_id.to_owned(),
        }
    }
}

/// Builds the exact `Fetch.fulfillRequest` payload with strict sandboxing headers.
#[must_use]
pub fn build_custom_fulfill_params(request_id: &str, html: &str) -> Value {
    json!({
        "requestId": request_id,
        "responseCode": 200,
        "responseHeaders": [
            { "name": "Content-Type", "value": "text/html; charset=utf-8" },
            { "name": "Content-Security-Policy", "value": CUSTOM_TEMPLATE_CSP },
            { "name": "X-Content-Type-Options", "value": "nosniff" },
            { "name": "Referrer-Policy", "value": "no-referrer" },
            { "name": "Permissions-Policy", "value": "camera=(), microphone=(), geolocation=(), usb=(), serial=()" }
        ],
        "body": BASE64_STANDARD.encode(html.as_bytes()),
    })
}

/// Builds the `Fetch.failRequest` payload for blocked custom-template subresources.
#[must_use]
pub fn build_fail_request_params(request_id: &str) -> Value {
    json!({
        "requestId": request_id,
        "errorReason": "BlockedByClient",
    })
}

#[derive(Clone)]
struct CustomFetchRoute {
    expected_url: String,
    main_frame_id: String,
    html: Arc<String>,
}

struct BrowserConnection {
    next_id: AtomicU64,
    connected: AtomicBool,
    outgoing_tx: mpsc::Sender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    fetch_routes: Mutex<HashMap<String, CustomFetchRoute>>,
    events_tx: broadcast::Sender<CdpEvent>,
}

impl BrowserConnection {
    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    async fn send_command(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        if !self.is_connected() {
            return Err(RenderError::TargetClosed(
                "CDP browser WebSocket is closed.".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cmd = CdpCommand {
            id,
            method: method.to_owned(),
            params,
            session_id: session_id.map(ToOwned::to_owned),
        };
        let payload = serde_json::to_string(&cmd)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock();
            if !self.is_connected() {
                return Err(RenderError::TargetClosed(
                    "CDP browser WebSocket closed before command dispatch.".to_owned(),
                ));
            }
            guard.insert(id, tx);
        }

        if self.outgoing_tx.send(payload).await.is_err() {
            let _ = self.pending.lock().remove(&id);
            return Err(RenderError::TargetClosed(
                "CDP command channel closed.".to_owned(),
            ));
        }

        tokio::select! {
            () = cancel.cancelled() => {
                let _ = self.pending.lock().remove(&id);
                Err(RenderError::Cancelled)
            }
            res = rx => match res {
                Ok(inner) => inner,
                Err(_) => Err(RenderError::TargetClosed(
                    "CDP browser disconnected while awaiting command response.".to_owned(),
                )),
            }
        }
    }

    fn send_fire_and_forget(&self, session_id: Option<&str>, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cmd = CdpCommand {
            id,
            method: method.to_owned(),
            params,
            session_id: session_id.map(ToOwned::to_owned),
        };
        if let Ok(payload) = serde_json::to_string(&cmd) {
            match self.outgoing_tx.try_send(payload) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(payload)) => {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let tx = self.outgoing_tx.clone();
                        drop(handle.spawn(async move {
                            let _ = tx.send(payload).await;
                        }));
                    }
                }
            }
        }
    }

    fn register_fetch_route(&self, session_id: String, route: CustomFetchRoute) {
        self.fetch_routes.lock().insert(session_id, route);
    }

    fn unregister_fetch_route(&self, session_id: &str) {
        self.fetch_routes.lock().remove(session_id);
    }

    fn fail_all_pending(&self, reason: &str) {
        self.connected.store(false, Ordering::Release);
        let waiters: Vec<oneshot::Sender<Result<Value>>> = {
            let mut guard = self.pending.lock();
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in waiters {
            let _ = tx.send(Err(RenderError::TargetClosed(reason.to_owned())));
        }
    }
}

/// Running `chrome-headless-shell` instance controlled directly over Chrome DevTools Protocol.
pub struct CdpBrowser {
    conn: Arc<BrowserConnection>,
    child: AsyncMutex<Option<Child>>,
    pid: Option<u32>,
    user_data_dir: PathBuf,
    closed: AtomicBool,
    io_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl CdpBrowser {
    /// Launches `chrome-headless-shell`, discovers its DevTools WebSocket from stderr,
    /// and establishes a multiplexed CDP connection.
    pub async fn launch(
        executable_path: &Path,
        launch_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Arc<Self>> {
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }

        let user_data_dir = create_temp_user_data_dir().await?;
        let args = build_launch_args(&user_data_dir);
        let mut cmd = Command::new(executable_path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Local rendering MUST NOT inherit ProviderProxy or system HTTP proxy settings.
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(var);
        }

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        #[cfg(unix)]
        {
            // SAFETY: `libc::setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and places
            // `chrome-headless-shell` and all its renderer/gpu children in a dedicated process group
            // so `kill(-pgid, SIGKILL)` cleanly reaps the entire tree on drop/timeout.
            #[expect(unsafe_code)]
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                remove_dir_best_effort(user_data_dir).await;
                return Err(RenderError::BrowserUnavailable(format!(
                    "Failed to spawn chrome-headless-shell at '{}': {err}",
                    executable_path.display()
                )));
            }
        };
        let pid = child.id();
        let Some(stderr) = child.stderr.take() else {
            terminate_process_tree(pid, &mut child).await;
            remove_dir_best_effort(user_data_dir).await;
            return Err(RenderError::Cdp(
                "chrome-headless-shell stderr pipe was unavailable.".to_owned(),
            ));
        };

        let mut reader = BufReader::new(stderr);
        let ws_url_res = tokio::select! {
            () = cancel.cancelled() => Err(RenderError::Cancelled),
            () = tokio::time::sleep(launch_timeout) => Err(RenderError::Timeout(
                "Timed out waiting for chrome-headless-shell DevTools WebSocket URL.".to_owned(),
            )),
            res = read_devtools_url(&mut reader) => res,
        };

        let ws_url = match ws_url_res {
            Ok(url) => url,
            Err(err) => {
                terminate_process_tree(pid, &mut child).await;
                remove_dir_best_effort(user_data_dir).await;
                return Err(err);
            }
        };

        // Keep draining stderr in the background so Chromium never deadlocks on a full pipe!
        let stderr_drain_task = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            debug!(target: "dtek_render::chrome_stderr", "{trimmed}");
                        }
                    }
                }
            }
        });

        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(32 * 1024 * 1024);
        ws_config.max_frame_size = Some(32 * 1024 * 1024);

        let connect_res = tokio::select! {
            () = cancel.cancelled() => Err(RenderError::Cancelled),
            () = tokio::time::sleep(launch_timeout) => Err(RenderError::Timeout(
                "Timed out connecting to chrome-headless-shell DevTools WebSocket.".to_owned(),
            )),
            res = tokio_tungstenite::connect_async_with_config(&ws_url, Some(ws_config), false) => {
                res.map(|(ws, _)| ws).map_err(|err| RenderError::Cdp(format!("CDP WebSocket connect failed: {err}")))
            }
        };

        let ws_stream = match connect_res {
            Ok(ws) => ws,
            Err(err) => {
                stderr_drain_task.abort();
                terminate_process_tree(pid, &mut child).await;
                remove_dir_best_effort(user_data_dir).await;
                return Err(err);
            }
        };

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<String>(512);
        let (events_tx, _) = broadcast::channel::<CdpEvent>(1024);
        let conn = Arc::new(BrowserConnection {
            next_id: AtomicU64::new(1),
            connected: AtomicBool::new(true),
            outgoing_tx,
            pending: Mutex::new(HashMap::new()),
            fetch_routes: Mutex::new(HashMap::new()),
            events_tx,
        });

        let writer_conn = Arc::clone(&conn);
        let writer_task = tokio::spawn(async move {
            while let Some(text) = outgoing_rx.recv().await {
                if let Err(err) = ws_sink.send(Message::Text(text.into())).await {
                    writer_conn.fail_all_pending(&format!("CDP WebSocket write error: {err}"));
                    break;
                }
            }
            let _ = ws_sink.close().await;
        });

        let reader_conn = Arc::clone(&conn);
        let reader_task = tokio::spawn(async move {
            while let Some(frame) = ws_source.next().await {
                match frame {
                    Ok(Message::Text(text)) => {
                        handle_incoming_frame(&reader_conn, text.as_str());
                    }
                    Ok(Message::Close(_)) => {
                        reader_conn.fail_all_pending("CDP WebSocket closed by browser.");
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        reader_conn.fail_all_pending(&format!("CDP WebSocket read error: {err}"));
                        break;
                    }
                }
            }
            reader_conn.fail_all_pending("CDP WebSocket stream ended.");
        });

        Ok(Arc::new(Self {
            conn,
            child: AsyncMutex::new(Some(child)),
            pid,
            user_data_dir,
            closed: AtomicBool::new(false),
            io_tasks: Mutex::new(vec![stderr_drain_task, writer_task, reader_task]),
        }))
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.conn.is_connected()
    }

    /// Creates a new page target in the default browser context and attaches with `flatten: true`.
    pub async fn create_page(&self, cancel: &CancellationToken) -> Result<CdpPage> {
        self.create_page_in_context(None, cancel).await
    }

    /// Creates an isolated incognito browser context (`Target.createBrowserContext`), opens a page
    /// inside it, and owns context disposal on page close/drop.
    pub async fn create_isolated_page(&self, cancel: &CancellationToken) -> Result<CdpPage> {
        let ctx = self
            .conn
            .send_command(
                None,
                "Target.createBrowserContext",
                json!({ "disposeOnDetach": true }),
                cancel,
            )
            .await?;
        let browser_context_id = ctx
            .get("browserContextId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RenderError::Cdp("Target.createBrowserContext missing browserContextId.".to_owned())
            })?
            .to_owned();

        match self
            .create_page_in_context(Some(browser_context_id.clone()), cancel)
            .await
        {
            Ok(page) => Ok(page),
            Err(err) => {
                let cleanup_token = CancellationToken::new();
                let _ = self
                    .conn
                    .send_command(
                        None,
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": browser_context_id }),
                        &cleanup_token,
                    )
                    .await;
                Err(err)
            }
        }
    }

    async fn create_page_in_context(
        &self,
        browser_context_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<CdpPage> {
        let mut params = json!({ "url": "about:blank" });
        if let Some(ref ctx_id) = browser_context_id {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("browserContextId".to_owned(), Value::String(ctx_id.clone()));
            }
        }
        let target_res = self
            .conn
            .send_command(None, "Target.createTarget", params, cancel)
            .await?;
        let target_id = target_res
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| RenderError::Cdp("Target.createTarget missing targetId.".to_owned()))?
            .to_owned();

        let attach_res = self
            .conn
            .send_command(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                cancel,
            )
            .await;

        let session_id = match attach_res {
            Ok(val) => match val.get("sessionId").and_then(Value::as_str) {
                Some(id) => id.to_owned(),
                None => {
                    self.conn.send_fire_and_forget(
                        None,
                        "Target.closeTarget",
                        json!({ "targetId": target_id }),
                    );
                    return Err(RenderError::Cdp(
                        "Target.attachToTarget missing sessionId.".to_owned(),
                    ));
                }
            },
            Err(err) => {
                self.conn.send_fire_and_forget(
                    None,
                    "Target.closeTarget",
                    json!({ "targetId": target_id }),
                );
                return Err(err);
            }
        };

        Ok(CdpPage {
            conn: Arc::clone(&self.conn),
            target_id,
            session_id,
            browser_context_id,
            closed: AtomicBool::new(false),
        })
    }

    /// Gracefully closes the browser via CDP `Browser.close`, force-kills its process tree if needed,
    /// and removes the temporary `--user-data-dir`.
    pub async fn shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.conn.is_connected() {
            let close_token = CancellationToken::new();
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.conn
                    .send_command(None, "Browser.close", json!({}), &close_token),
            )
            .await;
        }
        self.conn.fail_all_pending("Browser shutting down.");

        let tasks: Vec<JoinHandle<()>> = self.io_tasks.lock().drain(..).collect();
        for task in tasks {
            task.abort();
        }

        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let exited = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            if !matches!(exited, Ok(Ok(_))) {
                terminate_process_tree(self.pid, &mut child).await;
            }
        }
        drop(child_guard);
        remove_dir_best_effort(self.user_data_dir.clone()).await;
    }
}

impl Drop for CdpBrowser {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.conn.fail_all_pending("Browser dropped.");
        for task in self.io_tasks.get_mut().drain(..) {
            task.abort();
        }
        // Synchronously kill the dedicated process group BEFORE `self.child` drops and reaps `pid`,
        // preventing both orphaned Chromium child processes and Linux PID-reuse races.
        if let Some(ref mut child) = *self.child.get_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                if let Some(pid) = self.pid {
                    kill_process_tree_sync(pid);
                }
            }
            let _ = child.start_kill();
        }
        let dir = self.user_data_dir.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(&dir);
            }));
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

impl BrowserBackend for CdpBrowser {
    type Page = CdpPage;

    fn is_connected(&self) -> bool {
        CdpBrowser::is_connected(self)
    }

    fn new_page(&self) -> BoxFuture<'_, Result<Self::Page>> {
        Box::pin(async move {
            let token = CancellationToken::new();
            self.create_page(&token).await
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.shutdown().await;
        })
    }
}

/// Active CDP page target attached via a flattened session.
pub struct CdpPage {
    conn: Arc<BrowserConnection>,
    target_id: String,
    session_id: String,
    browser_context_id: Option<String>,
    closed: AtomicBool,
}

impl CdpPage {
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn send(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.conn
            .send_command(Some(&self.session_id), method, params, cancel)
            .await
    }

    pub async fn enable_page_and_runtime(&self, cancel: &CancellationToken) -> Result<()> {
        let _ = self.send("Page.enable", json!({}), cancel).await?;
        let _ = self.send("Runtime.enable", json!({}), cancel).await?;
        Ok(())
    }

    pub async fn add_script_on_new_document(
        &self,
        source: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _ = self
            .send(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": source }),
                cancel,
            )
            .await?;
        Ok(())
    }

    pub async fn set_viewport(
        &self,
        width: u32,
        height: u32,
        device_scale_factor: f64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _ = self
            .send(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": device_scale_factor,
                    "mobile": false,
                }),
                cancel,
            )
            .await?;
        Ok(())
    }

    /// Configures strict custom-template sandboxing (JS disabled, SW bypassed, `Fetch.enable`
    /// fulfilling ONLY `expected_url` with strict CSP and failing every other request).
    pub async fn configure_custom_sandbox(
        &self,
        expected_url: &str,
        html: String,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _ = self.send("Page.enable", json!({}), cancel).await?;
        let frame_tree = self.send("Page.getFrameTree", json!({}), cancel).await?;
        let main_frame_id = frame_tree
            .get("frameTree")
            .and_then(|ft| ft.get("frame"))
            .and_then(|f| f.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                RenderError::Cdp("Page.getFrameTree did not return main frame id.".to_owned())
            })?
            .to_owned();

        let _ = self
            .send(
                "Emulation.setScriptExecutionDisabled",
                json!({ "value": true }),
                cancel,
            )
            .await?;
        let _ = self.send("Network.enable", json!({}), cancel).await?;
        let _ = self
            .send(
                "Network.setBypassServiceWorker",
                json!({ "bypass": true }),
                cancel,
            )
            .await?;

        self.conn.register_fetch_route(
            self.session_id.clone(),
            CustomFetchRoute {
                expected_url: expected_url.to_owned(),
                main_frame_id,
                html: Arc::new(html),
            },
        );

        let _ = self
            .send(
                "Fetch.enable",
                json!({
                    "patterns": [{ "urlPattern": "*", "requestStage": "Request" }]
                }),
                cancel,
            )
            .await?;
        Ok(())
    }

    /// Navigates the page to `url` and awaits `Page.loadEventFired` (monitoring target crashes).
    pub async fn navigate_and_wait_load(
        &self,
        url: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut events = self.conn.events_tx.subscribe();
        let nav_res = self
            .send("Page.navigate", json!({ "url": url }), cancel)
            .await?;
        if let Some(err_text) = nav_res.get("errorText").and_then(Value::as_str) {
            if !err_text.is_empty() {
                return Err(RenderError::Cdp(format!(
                    "Page navigation failed: {err_text}"
                )));
            }
        }
        let session = self.session_id.clone();
        let target_id = self.target_id.clone();
        let wait_fut = async {
            loop {
                match events.recv().await {
                    Ok(ev) if ev.session_id.as_deref() == Some(session.as_str()) => {
                        if ev.method == "Page.loadEventFired" {
                            return Ok(());
                        }
                        if matches!(
                            ev.method.as_str(),
                            "Inspector.targetCrashed"
                                | "Inspector.targetDestroyed"
                                | "Inspector.detached"
                        ) {
                            return Err(RenderError::TargetClosed(
                                "Browser target crashed or detached during navigation.".to_owned(),
                            ));
                        }
                    }
                    Ok(ev) if ev.session_id.is_none() => {
                        let matches_target = ev
                            .params
                            .get("targetId")
                            .and_then(Value::as_str)
                            .is_some_and(|id| id == target_id)
                            || ev
                                .params
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .is_some_and(|sid| sid == session);
                        if matches_target
                            && matches!(
                                ev.method.as_str(),
                                "Target.detachedFromTarget"
                                    | "Target.targetDestroyed"
                                    | "Target.targetCrashed"
                            )
                        {
                            return Err(RenderError::TargetClosed(
                                "Browser target destroyed or detached during navigation.".to_owned(),
                            ));
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(RenderError::TargetClosed(
                            "CDP event channel closed during navigation.".to_owned(),
                        ));
                    }
                }
            }
            loop {
                let ready = self
                    .evaluate_json(
                        "document.readyState === 'complete' && window.location.href !== 'about:blank'",
                        false,
                        cancel,
                    )
                    .await?;
                if ready == Value::Bool(true) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };

        tokio::select! {
            () = cancel.cancelled() => Err(RenderError::Cancelled),
            () = tokio::time::sleep(timeout) => Err(RenderError::Timeout(
                "Timed out waiting for Page.loadEventFired.".to_owned(),
            )),
            res = wait_fut => res,
        }
    }

    /// Evaluates a JavaScript expression in the page DevTools context (`returnByValue: true`).
    pub async fn evaluate_json(
        &self,
        expression: &str,
        await_promise: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let res = self
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": await_promise,
                }),
                cancel,
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("JavaScript evaluation threw an exception");
            return Err(RenderError::Cdp(desc.to_owned()));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Polls until `selector` matches a visible element (`width > 0 && height > 0`).
    pub async fn wait_for_visible_selector(
        &self,
        selector: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let selector_json = serde_json::to_string(selector)?;
        let expr = format!(
            "(() => {{ const el = document.querySelector({selector_json}); \
             if (!el) return false; \
             const r = el.getBoundingClientRect(); \
             return r.width > 0 && r.height > 0; }})()"
        );
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(RenderError::Timeout(format!(
                    "Timed out waiting for visible selector '{selector}'."
                )));
            }
            if self
                .evaluate_json(&expr, false, cancel)
                .await?
                .as_bool()
                .unwrap_or(false)
            {
                return Ok(());
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(RenderError::Cancelled),
                () = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }

    /// Measures an element's bounding box in document coordinates, or `None` if absent/empty.
    pub async fn measure_selector(
        &self,
        selector: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<CaptureClip>> {
        let selector_json = serde_json::to_string(selector)?;
        let expr = format!(
            "(() => {{ const el = document.querySelector({selector_json}); \
             if (!el) return null; \
             const r = el.getBoundingClientRect(); \
             return {{ x: r.left + window.scrollX, y: r.top + window.scrollY, width: r.width, height: r.height }}; }})()"
        );
        let val = self.evaluate_json(&expr, false, cancel).await?;
        if val.is_null() {
            return Ok(None);
        }
        let x = val.get("x").and_then(Value::as_f64).unwrap_or(0.0);
        let y = val.get("y").and_then(Value::as_f64).unwrap_or(0.0);
        let width = val.get("width").and_then(Value::as_f64).unwrap_or(0.0);
        let height = val.get("height").and_then(Value::as_f64).unwrap_or(0.0);
        if width <= 0.0 || height <= 0.0 {
            return Ok(None);
        }
        Ok(Some(CaptureClip {
            x: x.max(0.0),
            y: y.max(0.0),
            width,
            height,
            scale: 1.0,
        }))
    }

    /// Captures a PNG screenshot, optionally clipped to `clip` (`captureBeyondViewport: true`).
    pub async fn capture_png(
        &self,
        clip: Option<CaptureClip>,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        let mut params = json!({
            "format": "png",
            "fromSurface": true,
            "captureBeyondViewport": true,
        });
        if let Some(c) = clip {
            if let Some(obj) = params.as_object_mut() {
                obj.insert(
                    "clip".to_owned(),
                    json!({
                        "x": c.x,
                        "y": c.y,
                        "width": c.width,
                        "height": c.height,
                        "scale": c.scale,
                    }),
                );
            }
        }
        let res = self.send("Page.captureScreenshot", params, cancel).await?;
        let encoded = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| RenderError::Cdp("Page.captureScreenshot missing data.".to_owned()))?;
        BASE64_STANDARD
            .decode(encoded)
            .map_err(|err| RenderError::Cdp(format!("Invalid base64 PNG from CDP: {err}")))
    }

    /// Closes this target and disposes its isolated browser context (if any).
    pub async fn close_target(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.conn.unregister_fetch_route(&self.session_id);
        let cleanup_token = CancellationToken::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.conn.send_command(
                None,
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                &cleanup_token,
            ),
        )
        .await;
        if let Some(ref ctx_id) = self.browser_context_id {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.conn.send_command(
                    None,
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": ctx_id }),
                    &cleanup_token,
                ),
            )
            .await;
        }
    }
}

impl Drop for CdpPage {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.conn.unregister_fetch_route(&self.session_id);
        self.conn.send_fire_and_forget(
            None,
            "Target.closeTarget",
            json!({ "targetId": self.target_id }),
        );
        if let Some(ref ctx_id) = self.browser_context_id {
            self.conn.send_fire_and_forget(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": ctx_id }),
            );
        }
    }
}

impl PooledPage for CdpPage {
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.close_target().await;
        })
    }
}

fn handle_incoming_frame(conn: &BrowserConnection, raw: &str) {
    let parsed = match parse_cdp_message(raw) {
        Ok(msg) => msg,
        Err(err) => {
            warn!(error = %err, "Ignoring unparseable CDP message.");
            return;
        }
    };
    match parsed {
        CdpIncomingMessage::Response { id, result, error } => {
            if let Some(waiter) = conn.pending.lock().remove(&id) {
                let outcome = match error {
                    Some(err) => {
                        let msg = match err.data {
                            Some(data) if !data.is_empty() => format!("{} ({data})", err.message),
                            _ => err.message,
                        };
                        if msg.contains("Target closed")
                            || msg.contains("Session closed")
                            || msg.contains("Inspected target navigated or closed")
                        {
                            Err(RenderError::TargetClosed(msg))
                        } else {
                            Err(RenderError::Cdp(msg))
                        }
                    }
                    None => Ok(result.unwrap_or(Value::Null)),
                };
                let _ = waiter.send(outcome);
            }
        }
        CdpIncomingMessage::Event(event) => {
            if event.method == "Fetch.requestPaused" {
                if let Some(ref sid) = event.session_id {
                    let route = conn.fetch_routes.lock().get(sid).cloned();
                    if let Some(route) = route {
                        match decide_custom_fetch(
                            &route.expected_url,
                            Some(route.main_frame_id.as_str()),
                            &event.params,
                        ) {
                            CustomFetchDecision::FulfillMainDocument { request_id } => {
                                let params = build_custom_fulfill_params(&request_id, &route.html);
                                conn.send_fire_and_forget(
                                    Some(sid),
                                    "Fetch.fulfillRequest",
                                    params,
                                );
                            }
                            CustomFetchDecision::FailRequest { request_id } => {
                                let params = build_fail_request_params(&request_id);
                                conn.send_fire_and_forget(Some(sid), "Fetch.failRequest", params);
                            }
                            CustomFetchDecision::Ignore => {}
                        }
                    }
                }
            }
            let _ = conn.events_tx.send(event);
        }
    }
}

async fn read_devtools_url<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<String> {
    let mut line = String::new();
    let mut recent_stderr = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            return Err(RenderError::BrowserUnavailable(format!(
                "chrome-headless-shell exited before publishing a DevTools WebSocket URL. {}",
                recent_stderr.trim()
            )));
        }
        if let Some(url) = parse_devtools_ws_url(&line) {
            return Ok(url);
        }
        if recent_stderr.len() < 1024 {
            recent_stderr.push_str(&line);
        }
    }
}

/// Creates an exclusive, unpredictable temporary Chromium user-data directory (`0o700` on Unix).
pub async fn create_temp_user_data_dir() -> Result<PathBuf> {
    let path = tokio::task::spawn_blocking(|| {
        let mut builder = tempfile::Builder::new();
        builder.prefix("dtek-cdp-profile-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?;
        Ok::<PathBuf, std::io::Error>(dir.keep())
    })
    .await
    .map_err(|err| RenderError::Io(std::io::Error::other(err)))??;
    Ok(path)
}

async fn remove_dir_best_effort(dir: PathBuf) {
    for attempt in 0..3 {
        let target = dir.clone();
        let outcome = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&target)).await;
        match outcome {
            Ok(Ok(())) => return,
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => return,
            _ if attempt < 2 => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ => return,
        }
    }
}

async fn terminate_process_tree(pid: Option<u32>, child: &mut Child) {
    if let Some(pid) = pid {
        kill_process_tree_by_pid(pid).await;
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

async fn kill_process_tree_by_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = tokio::task::spawn_blocking(move || kill_process_tree_sync(pid)).await;
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = tokio::time::timeout(Duration::from_secs(3), cmd.status()).await;
    }
}

fn kill_process_tree_sync(pid: u32) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = i32::try_from(pid) {
            if pgid > 0 {
                // SAFETY: `pgid` is a positive process group ID created by our child's `setpgid(0, 0)`.
                // Negating it targets only that dedicated child process group.
                #[expect(unsafe_code)]
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}
