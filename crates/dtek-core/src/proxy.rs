use std::collections::{BTreeMap, HashSet};

use reqwest::redirect::Policy;
use url::Url;

use crate::error::CoreError;

/// Environment variable specifying the loopback HTTP proxy URL.
pub const URL_ENV_VAR: &str = "DTEK_PROVIDER_PROXY_URL";

/// Environment variable requiring fail-closed provider proxy configuration (`"true"` / `"false"`).
pub const REQUIRED_ENV_VAR: &str = "DTEK_PROVIDER_PROXY_REQUIRED";

const ERR_INVALID_REQUIRED: &str = "Provider proxy requirement must be true or false.";
const ERR_REQUIRED_MISSING: &str = "A provider proxy is required but not configured.";
const ERR_INVALID_ENDPOINT: &str =
    "Provider proxy must be a credentialless HTTP IPv4 loopback endpoint.";

const CONTROLLED_CHROME_FLAGS: [&str; 11] = [
    "--proxy-server",
    "--no-proxy-server",
    "--proxy-pac-url",
    "--proxy-auto-detect",
    "--proxy-bypass-list",
    "--host-resolver-rules",
    "--enable-quic",
    "--disable-quic",
    "--force-webrtc-ip-handling-policy",
    "--dns-prefetch-disable",
    "--disable-background-networking",
];

const PROXY_ENV_VARS: [&str; 4] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

/// Validated credentialless HTTP IPv4 loopback proxy endpoint (`http://127.0.0.1:<port>/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProxyEndpoint {
    url: Url,
    port: u16,
}

impl ProviderProxyEndpoint {
    /// Returns the normalized URL string (with trailing `/`).
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    /// Returns the URL without trailing `/`, suitable for Chrome `--proxy-server=...`.
    pub fn without_trailing_slash(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Returns the loopback TCP port (`1..=65535`).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns the underlying parsed `Url`.
    pub fn url(&self) -> &Url {
        &self.url
    }
}

/// Fail-closed provider proxy configuration matching `Shared/ProviderProxy.cs`.
pub struct ProviderProxy;

impl ProviderProxy {
    /// Reads and validates the provider proxy endpoint from the process environment.
    pub fn read_endpoint() -> Result<Option<ProviderProxyEndpoint>, CoreError> {
        Self::read_endpoint_from(|key| std::env::var(key).ok())
    }

    /// Reads and validates the provider proxy endpoint using a custom environment lookup function.
    ///
    /// Never leaks the configured URL or underlying parse error text into the returned error.
    pub fn read_endpoint_from<F>(read_env: F) -> Result<Option<ProviderProxyEndpoint>, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let required_text = read_env(REQUIRED_ENV_VAR);
        let required = match required_text.as_deref() {
            None | Some("") => false,
            Some(text) => {
                let trimmed = text.trim();
                if trimmed.eq_ignore_ascii_case("true") {
                    true
                } else if trimmed.eq_ignore_ascii_case("false") {
                    false
                } else {
                    return Err(CoreError::ProviderProxy(ERR_INVALID_REQUIRED));
                }
            }
        };

        let configured = read_env(URL_ENV_VAR);
        let Some(raw) = configured.as_deref().filter(|s| !s.trim().is_empty()) else {
            if required {
                return Err(CoreError::ProviderProxy(ERR_REQUIRED_MISSING));
            }
            return Ok(None);
        };

        Self::validate_endpoint_str(raw).map(Some)
    }

    /// Validates a raw URL string against the strict credentialless HTTP IPv4 loopback rules.
    pub fn validate_endpoint_str(raw: &str) -> Result<ProviderProxyEndpoint, CoreError> {
        if raw.chars().any(char::is_whitespace)
            || raw.contains('\\')
            || raw.contains('?')
            || raw.contains('#')
        {
            return Err(CoreError::ProviderProxy(ERR_INVALID_ENDPOINT));
        }

        let parsed = Url::parse(raw).map_err(|_| CoreError::ProviderProxy(ERR_INVALID_ENDPOINT))?;

        if parsed.scheme() != "http"
            || parsed.host_str() != Some("127.0.0.1")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || parsed.path() != "/"
        {
            return Err(CoreError::ProviderProxy(ERR_INVALID_ENDPOINT));
        }

        // `url::Url::parse("http://127.0.0.1:0")` yields `Some(0)`, while `:80` yields
        // `port() == None` and `port_or_known_default() == Some(80)`.
        let port = match parsed.port_or_known_default() {
            Some(p) if p >= 1 => p,
            _ => return Err(CoreError::ProviderProxy(ERR_INVALID_ENDPOINT)),
        };

        Ok(ProviderProxyEndpoint { url: parsed, port })
    }

    /// Configures a `reqwest::ClientBuilder` to route all traffic through `endpoint` fail-closed
    /// (ignoring `NO_PROXY`, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and loopback bypasses).
    ///
    /// CRITICAL: `.no_proxy()` is called BEFORE `.proxy(...)`, and `.no_proxy(None)` is set on the
    /// `reqwest::Proxy` so even `127.0.0.1` origins route through the proxy when `NO_PROXY=*`.
    /// When `endpoint` is `None`, `.no_proxy()` is also called so ambient `HTTP_PROXY` /
    /// `HTTPS_PROXY` / `ALL_PROXY` environment variables cannot hijack outbound traffic.
    pub fn configure_reqwest_builder(
        builder: reqwest::ClientBuilder,
        endpoint: Option<&ProviderProxyEndpoint>,
    ) -> Result<reqwest::ClientBuilder, CoreError> {
        match endpoint {
            Some(ep) => {
                let proxy = reqwest::Proxy::all(ep.as_str())
                    .map_err(|_| CoreError::ProxyClientBuild)?
                    .no_proxy(None);
                Ok(builder.no_proxy().proxy(proxy))
            }
            None => Ok(builder.no_proxy()),
        }
    }

    /// Builds a `reqwest::ClientBuilder` configured with the process environment's `ProviderProxy`
    /// and the specified redirect policy.
    pub fn create_reqwest_builder(
        allow_auto_redirect: bool,
    ) -> Result<reqwest::ClientBuilder, CoreError> {
        Self::create_reqwest_builder_from(|k| std::env::var(k).ok(), allow_auto_redirect)
    }

    /// Builds a `reqwest::ClientBuilder` configured with a custom env lookup and redirect policy.
    pub fn create_reqwest_builder_from<F>(
        read_env: F,
        allow_auto_redirect: bool,
    ) -> Result<reqwest::ClientBuilder, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let endpoint = Self::read_endpoint_from(read_env)?;
        let mut builder = reqwest::Client::builder();
        if !allow_auto_redirect {
            builder = builder.redirect(Policy::none());
        }
        Self::configure_reqwest_builder(builder, endpoint.as_ref())
    }

    /// Applies `ProviderProxy` flags and environment scrubbing to Chrome launch options,
    /// matching `ProviderProxy.ApplyLaunchOptions` (`Shared/ProviderProxy.cs:46-76`).
    pub fn apply_chrome_launch_options<F>(
        args: Vec<String>,
        env: &mut BTreeMap<String, String>,
        inherited_env_keys: &[String],
        read_env: F,
    ) -> Result<Vec<String>, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let Some(endpoint) = Self::read_endpoint_from(read_env)? else {
            return Ok(args);
        };

        let mut filtered: Vec<String> = args
            .into_iter()
            .filter(|arg| !is_controlled_chrome_flag(arg))
            .collect();

        filtered.extend([
            format!("--proxy-server={}", endpoint.without_trailing_slash()),
            "--proxy-bypass-list=<-loopback>".to_string(),
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1".to_string(),
            "--disable-quic".to_string(),
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
            "--dns-prefetch-disable".to_string(),
            "--disable-background-networking".to_string(),
        ]);

        // Deduplicate preserving first occurrence (ordinal comparison).
        let mut seen = HashSet::with_capacity(filtered.len());
        filtered.retain(|arg| seen.insert(arg.clone()));

        // Scrub all inherited, existing, uppercase, and lowercase proxy env vars to empty string.
        let mut names_to_scrub: Vec<String> = Vec::new();
        for key in inherited_env_keys {
            if PROXY_ENV_VARS.iter().any(|p| p.eq_ignore_ascii_case(key)) {
                names_to_scrub.push(key.clone());
            }
        }
        for key in env.keys() {
            if PROXY_ENV_VARS.iter().any(|p| p.eq_ignore_ascii_case(key)) {
                names_to_scrub.push(key.clone());
            }
        }
        for var in PROXY_ENV_VARS {
            names_to_scrub.push(var.to_string());
            names_to_scrub.push(var.to_ascii_lowercase());
        }
        for name in names_to_scrub {
            env.insert(name, String::new());
        }

        Ok(filtered)
    }
}

fn is_controlled_chrome_flag(arg: &str) -> bool {
    let trimmed = arg.trim_start();
    let Some(rest) = trimmed
        .strip_prefix("--")
        .or_else(|| trimmed.strip_prefix('-'))
    else {
        return false;
    };
    let switch_name = rest.split('=').next().unwrap_or(rest);
    CONTROLLED_CHROME_FLAGS.iter().any(|controlled| {
        let name = controlled.strip_prefix("--").unwrap_or(controlled);
        switch_name.eq_ignore_ascii_case(name)
    })
}
