//! Rate limits and per-IP accounting.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;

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
        self.refill();
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// How long until a token is available.
    pub(crate) fn wait_time(&mut self) -> Duration {
        self.wait_for_token().unwrap_or_default()
    }

    /// How long until a token is available, or `None` if it cannot refill.
    pub(crate) fn wait_for_token(&mut self) -> Option<Duration> {
        self.refill();
        if self.tokens >= 1.0 {
            Some(Duration::ZERO)
        } else if self.rate <= 0.0 {
            None
        } else {
            Some(Duration::from_secs_f64((1.0 - self.tokens) / self.rate))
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
}

/// Per-IP request bucket (shared by WebSocket and REST) and connection count.
#[derive(Debug)]
pub(crate) struct IpLimits {
    table: Mutex<HashMap<IpAddr, IpEntry>>,
    rate: u32,
    burst: u32,
    max_conns: usize,
}

impl IpLimits {
    pub(crate) fn new(rate: u32, burst: u32, max_conns: usize) -> Self {
        Self {
            table: Mutex::new(HashMap::new()),
            rate,
            burst,
            max_conns,
        }
    }

    fn with_entry<R>(&self, ip: IpAddr, f: impl FnOnce(&mut IpEntry) -> R) -> R {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = table.entry(ip).or_insert_with(|| IpEntry {
            conns: 0,
            tcp_conns: 0,
            md_subscribers: 0,
            bucket: RateLimiter::new(self.rate, self.burst),
        });
        f(entry)
    }

    /// Takes one request token for `ip`.
    pub(crate) fn allow(&self, ip: IpAddr) -> bool {
        self.with_entry(ip, |e| e.bucket.allow())
    }

    pub(crate) fn wait_for_token(&self, ip: IpAddr) -> Option<Duration> {
        self.with_entry(ip, |e| e.bucket.wait_for_token())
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

    pub(crate) fn acquire_tcp(&self, ip: IpAddr, cap: usize) -> bool {
        self.with_entry(ip, |e| {
            if e.tcp_conns >= cap {
                return false;
            }
            e.tcp_conns += 1;
            true
        })
    }

    pub(crate) fn release_tcp(&self, ip: IpAddr) {
        self.with_entry(ip, |e| e.tcp_conns -= 1);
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

    /// Forgets addresses with no connections and a full bucket.
    pub(crate) fn prune(&self) {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        table.retain(|_, e| {
            e.conns > 0 || e.tcp_conns > 0 || e.md_subscribers > 0 || !e.bucket.is_full()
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
        assert_eq!(b.wait_for_token(), None);
    }

    #[test]
    fn per_ip_connection_cap() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let t = IpLimits::new(100, 100, 2);
        assert!(t.acquire_conn(ip) && t.acquire_conn(ip));
        assert!(!t.acquire_conn(ip));
        t.release_conn(ip);
        assert!(t.acquire_conn(ip));
    }

    #[test]
    fn market_data_slots_are_isolated_by_ip_and_survive_pruning() {
        let a = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let b = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let t = IpLimits::new(100, 100, 2);
        assert!(t.acquire_md(a, 1));
        t.prune();
        assert!(!t.acquire_md(a, 1));
        assert!(t.acquire_md(b, 1));
        t.release_md(a);
        assert!(t.acquire_md(a, 1));
        assert!(!t.acquire_md(b, 1));
    }
}
