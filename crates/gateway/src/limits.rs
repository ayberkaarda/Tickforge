//! Rate limits and per-IP accounting.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;

use crate::GatewayConfig;

/// Token bucket: `rate` tokens per second, up to `burst`.
#[derive(Debug, Clone)]
pub(crate) struct RateLimiter {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    pub(crate) fn new(rate: u32, burst: u32) -> Self {
        let burst = f64::from(burst.max(1));
        Self {
            rate: f64::from(rate),
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let refill = now.duration_since(self.last).as_secs_f64() * self.rate;
        self.tokens = (self.tokens + refill).min(self.burst);
        self.last = now;
    }

    /// Takes a token if one is available.
    pub(crate) fn allow(&mut self) -> bool {
        self.allow_cost(1)
    }

    pub(crate) fn allow_cost(&mut self, cost: usize) -> bool {
        let cost = cost as f64;
        self.refill();
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    /// Restores a cost paid for work that was rejected by another bucket.
    pub(crate) fn refund(&mut self, cost: usize) {
        self.tokens = (self.tokens + cost as f64).min(self.burst);
    }

    /// How long until a token is available.
    pub(crate) fn wait_time(&mut self) -> Duration {
        self.wait_for(1).unwrap_or_default()
    }

    /// How long until the cost can be paid, or `None` if it cannot be paid.
    pub(crate) fn wait_for(&mut self, cost: usize) -> Option<Duration> {
        let cost = cost as f64;
        self.refill();
        if self.tokens >= cost {
            Some(Duration::ZERO)
        } else if self.rate <= 0.0 || cost > self.burst {
            None
        } else {
            Some(Duration::from_secs_f64((cost - self.tokens) / self.rate))
        }
    }

    /// True when the bucket is full again (nothing to remember).
    fn is_full(&mut self) -> bool {
        self.refill();
        self.tokens >= self.burst
    }
}

#[derive(Debug)]
struct IpEntry {
    conns: usize,
    tcp_conns: usize,
    md_subscribers: usize,
    bucket: RateLimiter,
    ws_bytes: RateLimiter,
}

/// Per-IP request, WebSocket byte and connection limits, plus the total TCP count.
#[derive(Debug)]
pub(crate) struct IpLimits {
    table: Mutex<HashMap<IpAddr, IpEntry>>,
    rate: u32,
    burst: u32,
    ws_bytes_per_sec: u32,
    ws_byte_burst: u32,
    max_conns: usize,
    tcp_conns: AtomicUsize,
}

impl IpLimits {
    pub(crate) fn new(config: &GatewayConfig) -> Self {
        Self {
            table: Mutex::new(HashMap::new()),
            rate: config.ip_rate_per_sec,
            burst: config.ip_rate_burst,
            ws_bytes_per_sec: config.ip_ws_bytes_per_sec,
            ws_byte_burst: config.ip_ws_byte_burst,
            max_conns: config.max_connections_per_ip,
            tcp_conns: AtomicUsize::new(0),
        }
    }

    fn with_entry<R>(&self, ip: IpAddr, f: impl FnOnce(&mut IpEntry) -> R) -> R {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = table.entry(ip).or_insert_with(|| IpEntry {
            conns: 0,
            tcp_conns: 0,
            md_subscribers: 0,
            bucket: RateLimiter::new(self.rate, self.burst),
            ws_bytes: RateLimiter::new(self.ws_bytes_per_sec, self.ws_byte_burst),
        });
        f(entry)
    }

    /// Takes one request token for `ip`.
    pub(crate) fn allow(&self, ip: IpAddr) -> bool {
        self.with_entry(ip, |e| e.bucket.allow())
    }

    pub(crate) fn allow_ws(&self, ip: IpAddr, bytes: usize) -> bool {
        self.with_entry(ip, |e| {
            if !e.bucket.allow() {
                return false;
            }
            if e.ws_bytes.allow_cost(bytes) {
                return true;
            }
            e.bucket.refund(1);
            false
        })
    }

    pub(crate) fn wait_for_ws(&self, ip: IpAddr, bytes: usize) -> Option<Duration> {
        self.with_entry(ip, |e| {
            Some(e.bucket.wait_for(1)?.max(e.ws_bytes.wait_for(bytes)?))
        })
    }

    /// Counts a new connection from `ip` unless it is at its cap.
    pub(crate) fn acquire_conn(&self, ip: IpAddr) -> bool {
        self.with_entry(ip, |e| {
            if e.conns >= self.max_conns {
                false
            } else {
                e.conns += 1;
                true
            }
        })
    }

    pub(crate) fn release_conn(&self, ip: IpAddr) {
        self.with_entry(ip, |e| e.conns = e.conns.saturating_sub(1));
    }

    pub(crate) fn acquire_tcp(&self, ip: IpAddr, global_cap: usize, ip_cap: usize) -> bool {
        if self
            .tcp_conns
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(1).filter(|&next| next <= global_cap)
            })
            .is_err()
        {
            return false;
        }
        let acquired = self.with_entry(ip.to_canonical(), |e| {
            if e.tcp_conns >= ip_cap {
                return false;
            }
            e.tcp_conns += 1;
            true
        });
        if !acquired {
            self.tcp_conns.fetch_sub(1, Ordering::AcqRel);
        }
        acquired
    }

    pub(crate) fn release_tcp(&self, ip: IpAddr) {
        self.with_entry(ip.to_canonical(), |e| e.tcp_conns -= 1);
        self.tcp_conns.fetch_sub(1, Ordering::AcqRel);
    }

    pub(crate) fn acquire_md(&self, ip: IpAddr, cap: usize) -> bool {
        self.with_entry(ip, |e| {
            if e.md_subscribers >= cap {
                return false;
            }
            e.md_subscribers += 1;
            true
        })
    }

    pub(crate) fn release_md(&self, ip: IpAddr) {
        self.with_entry(ip, |e| e.md_subscribers -= 1);
    }

    /// Forgets addresses with no connections and full buckets.
    pub(crate) fn prune(&self) {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        table.retain(|_, e| {
            e.conns > 0
                || e.tcp_conns > 0
                || e.md_subscribers > 0
                || !e.bucket.is_full()
                || !e.ws_bytes.is_full()
        });
    }
}

/// The peer address of the TCP connection. Forwarding headers are ignored
/// (they are client-controlled); requests without connection info (in-process
/// calls) share the unspecified address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(ClientIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |c| {
                    c.0.ip().to_canonical()
                }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_allows_burst_then_waits() {
        let mut b = RateLimiter::new(10, 3);
        assert!(b.allow() && b.allow() && b.allow());
        assert!(!b.allow());
        let w = b.wait_time();
        assert!(
            w > Duration::ZERO && w <= Duration::from_millis(100),
            "{w:?}"
        );
    }

    #[test]
    fn exhausted_zero_rate_bucket_has_no_refill_deadline() {
        let mut b = RateLimiter::new(0, 1);
        assert!(b.allow());
        assert!(!b.allow());
        assert_eq!(b.wait_for(1), None);
    }

    #[test]
    fn rejected_ip_request_preserves_websocket_byte_tokens() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let t = IpLimits::new(&GatewayConfig {
            ip_rate_per_sec: 0,
            ip_rate_burst: 1,
            ip_ws_bytes_per_sec: 0,
            ip_ws_byte_burst: 4,
            ..GatewayConfig::default()
        });
        assert!(t.allow(ip));
        assert!(!t.allow_ws(ip, 4));
        assert!(t.with_entry(ip, |e| e.ws_bytes.allow_cost(4)));
    }

    #[test]
    fn per_ip_connection_cap() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let t = IpLimits::new(&GatewayConfig {
            max_connections_per_ip: 2,
            ..GatewayConfig::default()
        });
        assert!(t.acquire_conn(ip) && t.acquire_conn(ip));
        assert!(!t.acquire_conn(ip));
        t.release_conn(ip);
        assert!(t.acquire_conn(ip));
    }

    #[test]
    fn tcp_cap_is_shared_across_distinct_ips() {
        let a = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let b = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
        let t = IpLimits::new(&GatewayConfig::default());
        assert!(t.acquire_tcp(a, 2, 1));
        assert!(!t.acquire_tcp(a, 2, 1));
        assert!(t.acquire_tcp(b, 2, 1));
        let c = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
        assert!(!t.acquire_tcp(c, 2, 1));
        t.release_tcp(a);
        assert!(t.acquire_tcp(c, 2, 1));
    }

    #[tokio::test]
    async fn ipv4_mapped_ipv6_shares_per_ip_caps() {
        let t = IpLimits::new(&GatewayConfig {
            max_connections_per_ip: 1,
            ..GatewayConfig::default()
        });
        let ipv4: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:6000".parse().unwrap();
        assert!(t.acquire_tcp(ipv4.ip(), 2, 1));
        assert!(!t.acquire_tcp(mapped.ip(), 2, 1));
        t.release_tcp(ipv4.ip());
        assert!(t.acquire_tcp(mapped.ip(), 2, 1));
        t.release_tcp(mapped.ip());

        let mut ips = Vec::new();
        for peer in [ipv4, mapped] {
            let (mut parts, ()) = axum::http::Request::new(()).into_parts();
            parts.extensions.insert(ConnectInfo(peer));
            ips.push(
                ClientIp::from_request_parts(&mut parts, &())
                    .await
                    .unwrap()
                    .0,
            );
        }
        assert_eq!(ips[0], ips[1]);
        assert!(t.acquire_conn(ips[0]));
        assert!(!t.acquire_conn(ips[1]));
        assert!(t.acquire_md(ips[0], 1));
        assert!(!t.acquire_md(ips[1], 1));
    }

    #[test]
    fn market_data_slots_are_isolated_by_ip_and_survive_pruning() {
        let a = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let b = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let t = IpLimits::new(&GatewayConfig::default());
        assert!(t.acquire_md(a, 1));
        t.prune();
        assert!(!t.acquire_md(a, 1));
        assert!(t.acquire_md(b, 1));
        t.release_md(a);
        assert!(t.acquire_md(a, 1));
        assert!(!t.acquire_md(b, 1));
    }
}
