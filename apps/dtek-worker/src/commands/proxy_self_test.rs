//! `--provider-proxy-self-test` isolated transport probe.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/ProviderProxySmokeCommand.cs`:
//! - Never creates a daemon host, reads bot configuration, opens state DBs, polls Telegram,
//!   or touches an existing proxy.
//! - Supports `--http-failure-status <407|503>` (isolated loopback rejecting proxy + `NO_PROXY=*`
//!   poisoning verifying `origin_connections == 0` and `proxy_requests > 0`),
//!   `--failure-only`, and `--expected-exit <IPv4>`.

use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dtek_core::proxy::ProviderProxy;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

const PROXY_VARIABLE: &str = "DTEK_PROVIDER_PROXY_URL";
const REQUIRED_VARIABLE: &str = "DTEK_PROVIDER_PROXY_REQUIRED";
const BYPASS_VARIABLES: [&str; 2] = ["NO_PROXY", "no_proxy"];

/// Structured JSON output for an isolated 407/503 failure probe.
#[derive(Debug, Clone, Serialize)]
pub struct FailureResult {
    pub proxy_status: u16,
    pub proxy_requests: usize,
    pub origin_connections: usize,
    pub http_client_probes: usize,
    pub sockets_client_probes: usize,
    pub browser_probes: usize,
    pub no_proxy_poisoned: bool,
}

/// Structured JSON output for a positive exit-IP probe.
#[derive(Debug, Clone, Serialize)]
pub struct PositiveResult {
    pub http_exit: String,
    pub https_exit: String,
    pub sockets_https_exit: String,
    pub browser_exit: Option<String>,
    pub browser_ajax_exit: Option<String>,
}

/// Runs `--provider-proxy-self-test` with the given raw CLI args (matching `ProviderProxySmokeCommand.RunAsync`).
pub async fn run(args: &[String], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    if let [first, second, third] = args {
        if first == "--provider-proxy-self-test" && second == "--http-failure-status" {
            if let Ok(status) = third.parse::<u16>() {
                if status == 407 || status == 503 {
                    return match run_http_failure_probe(status).await {
                        Ok(isolated) => {
                            if let Ok(json) = serde_json::to_string(&serde_json::json!({
                                "ok": true,
                                "isolated": isolated,
                            })) {
                                let _ = writeln!(stdout, "{json}");
                            }
                            0
                        }
                        Err(kind) => {
                            let _ = writeln!(stderr, "Provider HTTP proxy smoke failed: {kind}");
                            1
                        }
                    };
                }
            }
        }
    }

    let failure_only = args.iter().any(|arg| arg == "--failure-only");
    let expected_at = args.iter().position(|arg| arg == "--expected-exit");
    let expected = expected_at
        .and_then(|idx| args.get(idx + 1))
        .map(String::as_str);

    let expected_ip = expected.and_then(|ip| ip.parse::<Ipv4Addr>().ok());
    let valid_args = args.first().map(String::as_str) == Some("--provider-proxy-self-test")
        && ((failure_only && args.len() == 2)
            || (!failure_only
                && args.len() == 3
                && expected_at == Some(1)
                && expected_ip.is_some()));

    if !valid_args {
        let _ = writeln!(
            stderr,
            "Usage: --provider-proxy-self-test --expected-exit <IPv4> | --failure-only"
        );
        return 2;
    }

    let positive = if !failure_only {
        if std::env::var(REQUIRED_VARIABLE).ok().as_deref() != Some("true") {
            let _ = writeln!(
                stderr,
                "Provider proxy smoke failed: InvalidOperationException"
            );
            return 1;
        }
        let Some(expected_ipv4) = expected_ip else {
            return 2;
        };
        match run_positive_http_probe(expected_ipv4).await {
            Ok(res) => Some(res),
            Err(kind) => {
                let _ = writeln!(stderr, "Provider proxy smoke failed: {kind}");
                return 1;
            }
        }
    } else {
        None
    };

    let mut negative = Vec::with_capacity(2);
    for status in [407_u16, 503_u16] {
        match run_http_failure_probe(status).await {
            Ok(res) => negative.push(res),
            Err(kind) => {
                let _ = writeln!(stderr, "Provider proxy smoke failed: {kind}");
                return 1;
            }
        }
    }

    if let Ok(json) = serde_json::to_string(&serde_json::json!({
        "ok": true,
        "positive": positive,
        "negative": negative,
    })) {
        let _ = writeln!(stdout, "{json}");
    }
    0
}

async fn run_positive_http_probe(expected: Ipv4Addr) -> Result<PositiveResult, &'static str> {
    let endpoint = ProviderProxy::read_endpoint()
        .map_err(|_| "InvalidOperationException")?
        .ok_or("InvalidOperationException")?;
    let client = ProviderProxy::configure_reqwest_builder(
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
        Some(&endpoint),
    )
    .map_err(|_| "InvalidOperationException")?
    .timeout(Duration::from_secs(20))
    .build()
    .map_err(|_| "HttpRequestException")?;

    let http_exit = fetch_and_check_exit(&client, "http://api.ipify.org", expected).await?;
    let https_exit = fetch_and_check_exit(&client, "https://api.ipify.org", expected).await?;
    let sockets_https_exit =
        fetch_and_check_exit(&client, "https://api.ipify.org", expected).await?;

    Ok(PositiveResult {
        http_exit,
        https_exit,
        sockets_https_exit,
        browser_exit: None,
        browser_ajax_exit: None,
    })
}

async fn fetch_and_check_exit(
    client: &reqwest::Client,
    url: &str,
    expected: Ipv4Addr,
) -> Result<String, &'static str> {
    let body = client
        .get(url)
        .send()
        .await
        .map_err(|_| "HttpRequestException")?
        .error_for_status()
        .map_err(|_| "HttpRequestException")?
        .text()
        .await
        .map_err(|_| "HttpRequestException")?;
    let trimmed = body.trim();
    let parsed: IpAddr = trimmed.parse().map_err(|_| "InvalidOperationException")?;
    if parsed != IpAddr::V4(expected) {
        return Err("InvalidOperationException");
    }
    Ok(trimmed.to_string())
}

/// Runs an isolated loopback rejecting-proxy failure probe (status 407 or 503) without mutating
/// global process environment variables unnecessarily, proving fail-closed routing even when
/// `NO_PROXY=*` and `no_proxy=*` are configured.
pub async fn run_http_failure_probe(status: u16) -> Result<FailureResult, &'static str> {
    if status != 407 && status != 503 {
        return Err("ArgumentOutOfRangeException");
    }

    let http_origin = CountingOrigin::start().await.map_err(|_| "IoException")?;
    let https_origin = CountingOrigin::start().await.map_err(|_| "IoException")?;
    let rejecting_proxy = RejectingProxy::start(status)
        .await
        .map_err(|_| "IoException")?;

    // Construct an explicit env map with NO_PROXY=* poisoned, verifying `ProviderProxy` ignores bypasses.
    let mut poisoned_env = HashMap::new();
    poisoned_env.insert(PROXY_VARIABLE, rejecting_proxy.url());
    poisoned_env.insert(REQUIRED_VARIABLE, "true".to_string());
    for var in BYPASS_VARIABLES {
        poisoned_env.insert(var, "*".to_string());
    }

    let build_client = || -> Result<reqwest::Client, &'static str> {
        ProviderProxy::create_reqwest_builder_from(|key| poisoned_env.get(key).cloned(), false)
            .map_err(|_| "InvalidOperationException")?
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| "HttpRequestException")
    };

    let client_a = build_client()?;
    let client_b = build_client()?;
    let targets = [
        (
            http_origin.port(),
            format!("http://127.0.0.1:{}/probe", http_origin.port()),
        ),
        (
            https_origin.port(),
            format!("https://127.0.0.1:{}/probe", https_origin.port()),
        ),
    ];

    for client in [&client_a, &client_b] {
        for (port, target) in &targets {
            let before = rejecting_proxy.requests_for_port(*port);
            match client.get(target).send().await {
                Ok(resp) => {
                    if resp.status().as_u16() != status {
                        return Err("InvalidOperationException");
                    }
                }
                Err(_) => {
                    // HTTPS CONNECT rejected with 407/503 returns a transport error in reqwest.
                }
            }
            if rejecting_proxy.requests_for_port(*port) <= before {
                return Err("InvalidOperationException");
            }
            if http_origin.connections() + https_origin.connections() != 0 {
                return Err("InvalidOperationException");
            }
        }
    }

    let result = FailureResult {
        proxy_status: status,
        proxy_requests: rejecting_proxy.total_requests(),
        origin_connections: http_origin.connections() + https_origin.connections(),
        http_client_probes: 2,
        sockets_client_probes: 2,
        browser_probes: 0,
        no_proxy_poisoned: true,
    };

    rejecting_proxy.shutdown().await;
    http_origin.shutdown().await;
    https_origin.shutdown().await;
    Ok(result)
}

struct CountingOrigin {
    port: u16,
    connections: Arc<AtomicUsize>,
    stop_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for CountingOrigin {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl CountingOrigin {
    async fn start() -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let port = listener.local_addr()?.port();
        let connections = Arc::new(AtomicUsize::new(0));
        let count_ref = Arc::clone(&connections);
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((_stream, _)) => {
                                count_ref.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        Ok(Self {
            port,
            connections,
            stop_tx: Some(stop_tx),
            task: Some(task),
        })
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

struct RejectingProxy {
    port: u16,
    total_requests: Arc<AtomicUsize>,
    ports: Arc<Mutex<HashMap<u16, usize>>>,
    stop_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RejectingProxy {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl RejectingProxy {
    async fn start(status: u16) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let port = listener.local_addr()?.port();
        let total_requests = Arc::new(AtomicUsize::new(0));
        let ports = Arc::new(Mutex::new(HashMap::new()));
        let total_ref = Arc::clone(&total_requests);
        let ports_ref = Arc::clone(&ports);
        let (stop_tx, mut stop_rx) = oneshot::channel();

        let task = tokio::spawn(async move {
            let mut handlers: JoinSet<()> = JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = handlers.join_next(), if !handlers.is_empty() => {}
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let total = Arc::clone(&total_ref);
                        let port_counts = Arc::clone(&ports_ref);
                        handlers.spawn(async move {
                            let mut buf = [0_u8; 4096];
                            let mut filled = 0;
                            while let Some(dst) = buf.get_mut(filled..) {
                                if dst.is_empty() {
                                    break;
                                }
                                let Ok(Ok(n)) =
                                    tokio::time::timeout(Duration::from_secs(5), stream.read(dst))
                                        .await
                                else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                filled += n;
                                if buf
                                    .get(..filled)
                                    .is_some_and(|s| s.windows(4).any(|w| w == b"\r\n\r\n"))
                                {
                                    break;
                                }
                            }
                            let head = String::from_utf8_lossy(buf.get(..filled).unwrap_or(&[]));
                            let Some(first_line) = head.split("\r\n").next() else {
                                return;
                            };
                            let mut parts = first_line.split(' ');
                            let Some(method) = parts.next() else { return };
                            let Some(target) = parts.next() else { return };
                            let full_url = if method == "CONNECT" {
                                format!("http://{target}")
                            } else {
                                target.to_string()
                            };
                            if let Ok(parsed) = url::Url::parse(&full_url) {
                                if let Some(target_port) = parsed.port_or_known_default() {
                                    let mut map = port_counts.lock();
                                    *map.entry(target_port).or_insert(0) += 1;
                                }
                            }
                            total.fetch_add(1, Ordering::SeqCst);
                            let challenge = if status == 407 {
                                "Proxy-Authenticate: Basic realm=\"isolated-fixture\"\r\n"
                            } else {
                                ""
                            };
                            let resp = format!(
                                "HTTP/1.1 {status} Isolated Fixture\r\n{challenge}Content-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
            handlers.abort_all();
        });

        Ok(Self {
            port,
            total_requests,
            ports,
            stop_tx: Some(stop_tx),
            task: Some(task),
        })
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn total_requests(&self) -> usize {
        self.total_requests.load(Ordering::SeqCst)
    }

    fn requests_for_port(&self, port: u16) -> usize {
        self.ports.lock().get(&port).copied().unwrap_or(0)
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejecting_proxy_407_and_503_never_touch_origins() {
        for status in [407_u16, 503_u16] {
            let result = run_http_failure_probe(status).await.unwrap();
            assert_eq!(result.proxy_status, status);
            assert_eq!(result.origin_connections, 0);
            assert!(result.proxy_requests >= 4);
            assert!(result.no_proxy_poisoned);
        }
    }

    #[tokio::test]
    async fn cli_http_failure_status_returns_zero_and_json() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "--provider-proxy-self-test".into(),
                "--http-failure-status".into(),
                "407".into(),
            ],
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["isolated"]["proxy_status"], 407);
        assert_eq!(json["isolated"]["origin_connections"], 0);
    }

    #[tokio::test]
    async fn cli_failure_only_succeeds_without_chrome_executable() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &[
                "--provider-proxy-self-test".into(),
                "--failure-only".into(),
            ],
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["ok"], true);
        assert!(json["positive"].is_null());
        let negative = json["negative"].as_array().unwrap();
        assert_eq!(negative.len(), 2);
        assert_eq!(negative[0]["proxy_status"], 407);
        assert_eq!(negative[0]["origin_connections"], 0);
        assert_eq!(negative[1]["proxy_status"], 503);
        assert_eq!(negative[1]["origin_connections"], 0);
    }

    #[tokio::test]
    async fn drop_aborts_origin_and_rejecting_proxy_without_explicit_shutdown() {
        let origin = CountingOrigin::start().await.unwrap();
        let proxy = RejectingProxy::start(407).await.unwrap();
        let origin_port = origin.port();
        let proxy_port = proxy.port;
        assert!(origin_port > 0 && proxy_port > 0);
        drop(origin);
        drop(proxy);
        tokio::task::yield_now().await;
    }
}
