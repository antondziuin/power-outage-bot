use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use dashmap::DashMap;
use parking_lot::Mutex;

use crate::problem_details::json_error;
use crate::query_guard::strip_api_prefix;

const UPSTREAM_PATHS: &[&str] = &[
    "/cities",
    "/streets",
    "/houses",
    "/address-group",
    "/groups",
    "/schedule-image",
];

const MAX_BUCKETS: usize = 10_000;
const STALE_BUCKET_IDLE: Duration = Duration::from_secs(120);
const SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// Verified user identity placed in request extensions by authentication middleware.
#[derive(Debug, Clone)]
pub struct VerifiedWebAppIdentity {
    pub user_id: i64,
    pub authenticated_at_utc: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub requests_per_minute: u32,
    pub upstream_requests_per_minute: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            requests_per_minute: 120,
            upstream_requests_per_minute: 30,
        }
    }
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: u32,
    limit: u32,
    period: Duration,
    last_replenish: Instant,
    last_seen: Instant,
}

impl TokenBucket {
    fn new(per_minute: u32, now: Instant) -> Self {
        let clamped = per_minute.clamp(1, 60_000);
        let limit = (clamped / 2).max(1);
        let period = Duration::from_secs(60) / clamped;
        Self {
            tokens: limit,
            limit,
            period,
            last_replenish: now,
            last_seen: now,
        }
    }

    fn try_acquire(&mut self, now: Instant) -> Result<(), Duration> {
        self.last_seen = now;
        let elapsed = now.saturating_duration_since(self.last_replenish);
        if self.tokens < self.limit && elapsed >= self.period {
            let period_nanos = self.period.as_nanos().max(1);
            let added = u32::try_from(elapsed.as_nanos() / period_nanos).unwrap_or(self.limit);
            if added > 0 {
                let new_tokens = self.tokens.saturating_add(added).min(self.limit);
                if new_tokens == self.limit {
                    self.last_replenish = now;
                } else {
                    self.last_replenish += self.period.saturating_mul(added);
                }
                self.tokens = new_tokens;
            }
        }

        if self.tokens > 0 {
            if self.tokens == self.limit {
                self.last_replenish = now;
            }
            self.tokens -= 1;
            Ok(())
        } else {
            let since_last = now.saturating_duration_since(self.last_replenish);
            let retry = self.period.saturating_sub(since_last);
            Err(retry)
        }
    }
}

/// Chained per-user / per-IP token bucket rate limiter matching `TelegramWebAppRateLimiting.cs`.
#[derive(Debug)]
pub struct WebAppRateLimiter {
    api_prefix: String,
    config: RateLimitConfig,
    max_buckets: usize,
    buckets: DashMap<String, TokenBucket>,
    last_sweep: Mutex<Option<Instant>>,
}

impl WebAppRateLimiter {
    pub fn new(api_prefix: impl Into<String>, config: RateLimitConfig) -> Self {
        Self::with_max_buckets(api_prefix, config, MAX_BUCKETS)
    }

    pub fn with_max_buckets(
        api_prefix: impl Into<String>,
        config: RateLimitConfig,
        max_buckets: usize,
    ) -> Self {
        Self {
            api_prefix: api_prefix.into(),
            config,
            max_buckets: max_buckets.max(1),
            buckets: DashMap::new(),
            last_sweep: Mutex::new(None),
        }
    }

    pub fn check(&self, path: &str, client_key: &str, now: Instant) -> Result<(), u64> {
        if !self.config.enabled {
            return Ok(());
        }
        let Some(remaining) = strip_api_prefix(path, &self.api_prefix) else {
            return Ok(());
        };
        let route = remaining.trim_end_matches('/');
        if route.eq_ignore_ascii_case("/health") {
            return Ok(());
        }

        // First bucket: general API budget.
        let api_key = format!("api:{client_key}");
        self.acquire_bucket(
            &api_key,
            "overflow:api",
            self.config.requests_per_minute,
            now,
        )?;

        // Second chained bucket: upstream/renderer budget.
        if UPSTREAM_PATHS
            .iter()
            .any(|upstream| route.eq_ignore_ascii_case(upstream))
        {
            let upstream_key = format!("upstream:{client_key}");
            self.acquire_bucket(
                &upstream_key,
                "overflow:upstream",
                self.config.upstream_requests_per_minute,
                now,
            )?;
        }

        Ok(())
    }

    fn maybe_sweep_stale(&self, now: Instant) {
        let should_sweep = {
            let mut last = self.last_sweep.lock();
            match *last {
                Some(prev) if now.saturating_duration_since(prev) < SWEEP_INTERVAL => false,
                _ => {
                    *last = Some(now);
                    true
                }
            }
        };
        if should_sweep {
            // STALE_BUCKET_IDLE (120s) strictly exceeds the max full-refill window (<= 60s),
            // so any bucket untouched for 120s is guaranteed full and safe to evict.
            self.buckets
                .retain(|_, b| now.saturating_duration_since(b.last_seen) < STALE_BUCKET_IDLE);
        }
    }

    fn acquire_bucket(
        &self,
        key: &str,
        overflow_key: &str,
        per_minute: u32,
        now: Instant,
    ) -> Result<(), u64> {
        let effective_key = if self.buckets.contains_key(key) {
            key
        } else {
            if self.buckets.len() >= self.max_buckets {
                self.maybe_sweep_stale(now);
            }
            if self.buckets.len() >= self.max_buckets {
                overflow_key
            } else {
                key
            }
        };

        let mut entry = self
            .buckets
            .entry(effective_key.to_string())
            .or_insert_with(|| TokenBucket::new(per_minute, now));
        match entry.try_acquire(now) {
            Ok(()) => Ok(()),
            Err(retry_after) => {
                let secs = retry_after.as_secs_f64().ceil();
                let secs_u64 = if secs >= 1.0 && secs.is_finite() {
                    secs as u64
                } else {
                    1
                };
                Err(secs_u64.max(1))
            }
        }
    }
}

/// Extracts the effective client IP address for rate limiting.
///
/// Forwarded proxy headers (`X-Real-IP`, `X-Forwarded-For`) are trusted **only** when the
/// direct TCP peer is a loopback address (e.g. local nginx reverse proxy -> `127.0.0.1:8091`).
/// When `dtek-webapp` is exposed directly to a non-loopback peer, forwarded headers are ignored
/// so clients cannot spoof arbitrary IPs to bypass rate limits.
pub fn resolve_client_ip(headers: &HeaderMap, peer: Option<IpAddr>) -> Option<IpAddr> {
    let peer_ip = peer?;
    if !peer_ip.is_loopback() {
        return Some(peer_ip);
    }

    let real_ip_values: Vec<_> = headers.get_all("x-real-ip").iter().collect();
    if real_ip_values.len() == 1 {
        if let Some(parsed) = real_ip_values
            .first()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return Some(parsed);
        }
    }

    // Standard reverse proxies append `$remote_addr` to the right of `X-Forwarded-For`;
    // inspect from right to left so client-supplied leftmost entries cannot be spoofed.
    for val in headers.get_all("x-forwarded-for").iter().collect::<Vec<_>>().into_iter().rev() {
        if let Ok(raw) = val.to_str() {
            for candidate in raw.rsplit(',') {
                if let Ok(parsed) = candidate.trim().parse::<IpAddr>() {
                    return Some(parsed);
                }
            }
        }
    }

    Some(peer_ip)
}

/// Axum middleware running AFTER stateless authentication so limits track verified `user:{id}` or `ip:{ip}`.
pub async fn rate_limit_middleware(
    limiter: Arc<WebAppRateLimiter>,
    request: Request,
    next: Next,
) -> Response {
    let peer_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let client_key = if let Some(identity) = request.extensions().get::<VerifiedWebAppIdentity>() {
        format!("user:{}", identity.user_id)
    } else if let Some(ip) = resolve_client_ip(request.headers(), peer_ip) {
        format!("ip:{ip}")
    } else {
        "ip:unknown".to_string()
    };

    if let Err(retry_after_secs) = limiter.check(request.uri().path(), &client_key, Instant::now())
    {
        let mut resp = json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Забагато запитів. Зачекайте кілька секунд і повторіть.",
        );
        if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
            resp.headers_mut().insert(RETRY_AFTER, val);
        }
        return resp;
    }

    next.run(request).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn per_user_budget_and_health_exemption() {
        let limiter = WebAppRateLimiter::new(
            "api-stage",
            RateLimitConfig {
                enabled: true,
                requests_per_minute: 6,
                upstream_requests_per_minute: 6,
            },
        );
        let now = Instant::now();
        // 6/min -> burst 3 tokens.
        for _ in 0..3 {
            assert!(limiter.check("/api-stage/regions", "user:42", now).is_ok());
        }
        assert!(limiter.check("/api-stage/regions", "user:42", now).is_err());
        // Different user still allowed.
        assert!(limiter.check("/api-stage/regions", "user:43", now).is_ok());
        // Health never limited.
        for _ in 0..20 {
            assert!(limiter.check("/api-stage/health", "user:42", now).is_ok());
        }
    }

    #[test]
    fn supplier_backed_routes_have_tighter_budget() {
        let limiter = WebAppRateLimiter::new(
            "api-stage",
            RateLimitConfig {
                enabled: true,
                requests_per_minute: 600,
                upstream_requests_per_minute: 2,
            },
        );
        let now = Instant::now();
        // 2/min -> burst 1 token.
        assert!(limiter.check("/api-stage/streets", "user:42", now).is_ok());
        assert!(limiter.check("/api-stage/streets", "user:42", now).is_err());
        // Non-upstream route still succeeds.
        assert!(limiter.check("/api-stage/regions", "user:42", now).is_ok());
    }

    #[test]
    fn stale_buckets_are_evicted_and_rotating_keys_are_hard_capped() {
        let limiter = WebAppRateLimiter::with_max_buckets(
            "api",
            RateLimitConfig {
                enabled: true,
                requests_per_minute: 600,
                upstream_requests_per_minute: 600,
            },
            4,
        );
        let t0 = Instant::now();

        // Populate up to max_buckets (4) with distinct IPs.
        for i in 0..4 {
            assert!(limiter
                .check("/api/regions", &format!("ip:10.0.0.{i}"), t0)
                .is_ok());
        }
        assert_eq!(limiter.buckets.len(), 4);

        // Rotating-IP flood within 120s cannot grow map past max_buckets + 1 overflow bucket.
        for i in 4..50 {
            let _ = limiter.check(
                "/api/regions",
                &format!("ip:10.0.1.{i}"),
                t0 + Duration::from_secs(5),
            );
        }
        assert!(limiter.buckets.len() <= 5);

        // After STALE_BUCKET_IDLE (120s), all idle buckets are evicted even though tokens < limit.
        let t_later = t0 + STALE_BUCKET_IDLE + Duration::from_secs(20);
        assert!(limiter
            .check("/api/regions", "ip:10.0.2.1", t_later)
            .is_ok());
        assert_eq!(limiter.buckets.len(), 1);
    }

    #[test]
    fn resolve_client_ip_trusts_forwarded_headers_only_from_loopback_peer() {
        let loopback = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let loopback_v6 = Some(IpAddr::V6(Ipv6Addr::LOCALHOST));
        let public_peer = Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)));

        // Loopback + X-Real-IP -> uses X-Real-IP.
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", HeaderValue::from_static("198.51.100.42"));
        assert_eq!(
            resolve_client_ip(&h, loopback),
            Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)))
        );

        // Loopback + spoofed leftmost X-Forwarded-For -> uses rightmost proxy-appended IP.
        let mut h_xff = HeaderMap::new();
        h_xff.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 198.51.100.77"),
        );
        assert_eq!(
            resolve_client_ip(&h_xff, loopback_v6),
            Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77)))
        );

        // Non-loopback peer -> ignores both X-Real-IP and X-Forwarded-For!
        let mut h_spoof = HeaderMap::new();
        h_spoof.insert("x-real-ip", HeaderValue::from_static("1.2.3.4"));
        h_spoof.insert("x-forwarded-for", HeaderValue::from_static("5.6.7.8"));
        assert_eq!(resolve_client_ip(&h_spoof, public_peer), public_peer);

        // Loopback with invalid headers -> falls back to loopback peer IP.
        let mut h_bad = HeaderMap::new();
        h_bad.insert("x-real-ip", HeaderValue::from_static("not-an-ip"));
        assert_eq!(resolve_client_ip(&h_bad, loopback), loopback);
        assert_eq!(resolve_client_ip(&h_bad, None), None);
    }
}
