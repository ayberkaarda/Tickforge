//! Gateway settings and request validation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use axum::http::uri::Authority;
use axum::http::Uri;
use engine::journal::JournalConfig;
use engine::{EngineConfig, OrderKind, Price, Qty};

use crate::protocol::{AmendReq, NewOrderReq, OrderType, Reason, StpMode};
use crate::risk::RiskConfig;

/// Every tunable limit of the gateway. [`Default`] is the production setting.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Engine rings, batch size and book limits.
    pub engine: EngineConfig,
    /// Slots of the queue that funnels every connection into the bridge.
    /// When it is full, new commands are rejected with `overloaded`.
    pub command_queue: usize,
    /// Execution reports a connection may have unsent before the stall rule
    /// applies: past this, a connection that has not completed a socket write
    /// for `report_grace` is closed (1008). Past 64x this it is closed at once
    /// (memory bound). A reading client is never closed by a burst.
    pub session_queue: usize,
    /// See `session_queue`.
    pub report_grace: Duration,
    /// Longest a single socket write may take; a client that does not read is
    /// closed after this and frees its slots.
    pub write_timeout: Duration,
    /// How often the server pings an idle socket.
    pub ping_interval: Duration,
    /// A socket from which nothing (not even a pong) arrived for this long is closed.
    pub idle_timeout: Duration,
    /// Cancel a WebSocket session's resting orders when the socket closes.
    pub cancel_on_disconnect: bool,
    /// Market-data broadcast buffer; a subscriber further behind than this
    /// skips messages and sees a feed-sequence gap.
    pub md_buffer: usize,
    /// Most concurrent WebSocket connections.
    pub max_connections: usize,
    /// Most concurrent WebSocket connections from one IP address.
    pub max_connections_per_ip: usize,
    /// Most open TCP connections across all IPs, including upgraded sockets.
    pub max_tcp_connections: usize,
    /// Most open TCP connections from one IP, including upgraded sockets.
    pub max_tcp_connections_per_ip: usize,
    /// Longest time to receive a complete HTTP/1 request header.
    pub http_header_timeout: Duration,
    /// Longest time to read the full body of a REST request that uses one.
    pub http_body_timeout: Duration,
    /// Exact browser origins allowed on WebSocket and state-changing REST routes.
    /// WebSocket upgrades also allow origins that match a non-loopback IP literal
    /// in the Host header.
    pub allowed_origins: Vec<String>,
    /// Most concurrent market-data subscriptions (one per socket).
    pub max_md_subscribers: usize,
    /// Most concurrent market-data subscriptions from one IP address.
    pub max_md_subscribers_per_ip: usize,
    /// Application limit on one client message (WS text/binary or REST body).
    /// Larger messages get an error reply; the connection stays open.
    pub max_message_bytes: usize,
    /// Protocol limit on an inbound WebSocket frame or reassembled message.
    /// Larger frames or messages close the socket.
    pub ws_hard_limit_bytes: usize,
    /// Sustained WebSocket messages, including Ping and Pong, per second per connection.
    pub rate_per_sec: u32,
    /// Burst size of the per-connection token bucket.
    pub rate_burst: u32,
    /// Sustained requests per second per client IP, shared by WebSocket
    /// messages (including Ping and Pong) and rate-limited HTTP routes.
    pub ip_rate_per_sec: u32,
    /// Burst size of the per-IP token bucket.
    pub ip_rate_burst: u32,
    /// Sustained WebSocket payload bytes per second per connection.
    pub ws_bytes_per_sec: u32,
    /// Byte burst per WebSocket connection.
    pub ws_byte_burst: u32,
    /// Sustained WebSocket payload bytes per second across sockets from one IP.
    pub ip_ws_bytes_per_sec: u32,
    /// WebSocket byte burst shared by sockets from one IP.
    pub ip_ws_byte_burst: u32,
    /// Snapshots (subscribe or `snapshot` request) per second per connection.
    /// Requests beyond it are coalesced and served when the bucket refills.
    pub snapshot_rate_per_sec: u32,
    /// Burst size of the per-connection snapshot bucket.
    pub snapshot_burst: u32,
    /// Most levels per side in any snapshot (WebSocket or `GET /book`).
    pub snapshot_max_depth: usize,
    /// Most live orders one owner (socket session or REST session) may have.
    pub max_open_orders: usize,
    /// A REST session unused for this long expires; its orders are cancelled.
    pub rest_session_idle: Duration,
    /// Most concurrent REST sessions.
    pub max_rest_sessions: usize,
    /// Most concurrent REST sessions created from one IP address.
    pub max_rest_sessions_per_ip: usize,
    /// Most accounts per creating IP address: named accounts until they
    /// expire plus the ephemeral accounts of live unbound sessions.
    pub max_accounts_per_ip: usize,
    /// A named account with no bound session for this long expires.
    pub account_idle: Duration,
    /// Largest quantity a single order or amend may carry (protocol sanity
    /// limit, `qty_too_large`; the risk limit is `risk.max_order_size`).
    pub max_order_qty: i64,
    /// Largest limit price accepted.
    pub max_price: i64,
    /// Allowed conflation intervals in milliseconds (values are clamped).
    pub conflate_ms_range: (u64, u64),
    /// Most trades listed in one conflated message.
    pub conflated_trade_cap: usize,
    /// How long a REST order request waits for the engine.
    pub rest_timeout: Duration,
    /// After the bridge thread last had work, it keeps polling (spin, then
    /// yield) for this long instead of parking, so a command arriving within
    /// it does not pay for a thread wake-up. Costs up to one CPU core while
    /// traffic flows. Worth it only with a dedicated core: on a shared or
    /// virtualised host a thread that never yields its CPU is preempted for a
    /// whole host time slice, which made the tail worse in measurements (see
    /// `docs/OBSERVABILITY.md`). Zero (the default) parks as soon as nothing
    /// is outstanding.
    pub bridge_busy_poll: Duration,
    /// Period of the "latency window" log line (stage breakdown and thread
    /// CPU wait); zero disables it.
    pub latency_log_period: Duration,
    /// Pre-trade risk limits, per account (owner).
    pub risk: RiskConfig,
    /// Self-trade prevention mode of orders that do not choose one.
    pub default_stp: StpMode,
    /// Input journal and snapshots (M1). `None` (the default) keeps the
    /// engine in memory only; with a journal the gateway recovers the book
    /// on start (see `docs/ARCHITECTURE.md`, "Durability").
    pub journal: Option<JournalConfig>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            engine: EngineConfig::default(),
            command_queue: 8192,
            session_queue: 8192,
            report_grace: Duration::from_secs(5),
            write_timeout: Duration::from_secs(5),
            ping_interval: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(60),
            cancel_on_disconnect: true,
            md_buffer: 1 << 16,
            max_connections: 1024,
            max_connections_per_ip: 64,
            max_tcp_connections: 4096,
            max_tcp_connections_per_ip: 128,
            http_header_timeout: Duration::from_secs(5),
            http_body_timeout: Duration::from_secs(5),
            allowed_origins: LOCAL_TERMINAL_HOSTS
                .into_iter()
                .map(|host| format_origin("http", host, Some(DEFAULT_WEB_PORT)))
                .collect(),
            max_md_subscribers: 1024,
            max_md_subscribers_per_ip: 32,
            max_message_bytes: 4096,
            ws_hard_limit_bytes: 16 << 10,
            rate_per_sec: 5_000,
            rate_burst: 10_000,
            ip_rate_per_sec: 20_000,
            ip_rate_burst: 40_000,
            ws_bytes_per_sec: 1 << 20,
            ws_byte_burst: 2 << 20,
            ip_ws_bytes_per_sec: 4 << 20,
            ip_ws_byte_burst: 8 << 20,
            snapshot_rate_per_sec: 10,
            snapshot_burst: 20,
            snapshot_max_depth: 1000,
            max_open_orders: 1000,
            rest_session_idle: Duration::from_secs(15 * 60),
            max_rest_sessions: 10_000,
            max_rest_sessions_per_ip: 64,
            // One ephemeral account per socket: room for a full per-IP
            // socket budget (64) plus REST sessions and named accounts.
            max_accounts_per_ip: 128,
            account_idle: Duration::from_secs(30 * 60),
            max_order_qty: 1_000_000,
            max_price: 1_000_000_000,
            conflate_ms_range: (10, 10_000),
            conflated_trade_cap: 512,
            rest_timeout: Duration::from_secs(5),
            bridge_busy_poll: Duration::ZERO,
            latency_log_period: Duration::from_secs(10),
            risk: RiskConfig::default(),
            default_stp: StpMode::CancelNewest,
            journal: None,
        }
    }
}

/// A validated order-entry request, ready for the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    New {
        client_order_id: u64,
        side: engine::Side,
        kind: OrderKind,
        qty: Qty,
        stp: StpMode,
    },
    Cancel {
        order_id: u64,
    },
    Amend {
        order_id: u64,
        price: Option<Price>,
        qty: Qty,
    },
}

/// Environment variables read by [`GatewayConfig::apply_risk_env`].
pub const RISK_ENV: [&str; 11] = [
    "TICKFORGE_RISK_MAX_ORDER_SIZE",
    "TICKFORGE_RISK_MAX_NOTIONAL",
    "TICKFORGE_RISK_PRICE_BAND_BPS",
    "TICKFORGE_RISK_PRICE_BAND_TICKS",
    "TICKFORGE_RISK_MAX_POSITION",
    "TICKFORGE_STP_DEFAULT",
    "TICKFORGE_MAX_ACCOUNTS_PER_IP",
    "TICKFORGE_ACCOUNT_IDLE_S",
    "TICKFORGE_RISK_REFERENCE_TRADE_TTL_S",
    "TICKFORGE_RISK_REFERENCE_PRICE",
    "TICKFORGE_RISK_REFERENCE_COLLAR_BPS",
];

fn parse_stp(v: &str) -> Option<StpMode> {
    Some(match v {
        "none" => StpMode::None,
        "cancel_newest" => StpMode::CancelNewest,
        "cancel_oldest" => StpMode::CancelOldest,
        "cancel_both" => StpMode::CancelBoth,
        _ => return None,
    })
}

const DEFAULT_WEB_PORT: u16 = 3000;
const LOCAL_TERMINAL_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

fn format_origin(scheme: &str, host: &str, port: Option<u16>) -> String {
    match (scheme, port) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => format!("{scheme}://{host}"),
        (_, Some(port)) => format!("{scheme}://{host}:{port}"),
    }
}

fn authority_host(authority: &Authority) -> Option<&str> {
    if authority.as_str().contains('@') {
        return None;
    }
    let host = authority.host();
    let valid = !host.is_empty()
        && !host.contains('*')
        && (authority.as_str() == host || authority.port_u16().is_some());
    valid.then_some(host)
}

fn origin_host(uri: &Uri) -> Option<(String, Option<u16>)> {
    let authority = uri.authority()?;
    Some((
        authority_host(authority)?.to_ascii_lowercase(),
        authority.port_u16(),
    ))
}

fn ip_literal(host: &str) -> Option<IpAddr> {
    match host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some(ip) => ip.parse::<Ipv6Addr>().ok().map(IpAddr::V6),
        None => host.parse::<Ipv4Addr>().ok().map(IpAddr::V4),
    }
}

/// A serialized HTTP(S) origin matching the request's non-loopback IP literal.
/// Loopback origins are checked against the exact allow-list, including port.
pub(crate) fn origin_matches_host(origin: &str, host: &str) -> bool {
    let Some(origin) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    if origin.contains(['/', '?', '#']) || host.contains(['/', '?', '#']) {
        return false;
    }
    let (Ok(origin), Ok(host)) = (origin.parse::<Authority>(), host.parse::<Authority>()) else {
        return false;
    };
    match (authority_host(&origin), authority_host(&host)) {
        (Some(origin), Some(host)) => {
            origin.eq_ignore_ascii_case(host)
                && ip_literal(host).is_some_and(|ip| !ip.to_canonical().is_loopback())
        }
        _ => false,
    }
}

impl GatewayConfig {
    /// Overrides the global TCP cap, market-data caps and WebSocket byte budgets.
    /// Empty values keep the current settings. Other invalid values are logged.
    pub fn apply_transport_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        fn set<T: std::str::FromStr>(
            get: &impl Fn(&str) -> Option<String>,
            key: &str,
            into: &mut T,
        ) {
            let Some(raw) = get(key) else { return };
            match raw.trim() {
                "" => {}
                value => match value.parse() {
                    Ok(n) => *into = n,
                    Err(_) => tracing::warn!(key, value, "invalid value, keeping the default"),
                },
            }
        }
        set(
            &get,
            "TICKFORGE_MAX_TCP_CONNECTIONS",
            &mut self.max_tcp_connections,
        );
        set(
            &get,
            "TICKFORGE_MAX_MD_SUBSCRIBERS",
            &mut self.max_md_subscribers,
        );
        set(
            &get,
            "TICKFORGE_MAX_MD_SUBSCRIBERS_PER_IP",
            &mut self.max_md_subscribers_per_ip,
        );
        set(
            &get,
            "TICKFORGE_WS_BYTES_PER_SEC",
            &mut self.ws_bytes_per_sec,
        );
        set(&get, "TICKFORGE_WS_BYTE_BURST", &mut self.ws_byte_burst);
        set(
            &get,
            "TICKFORGE_IP_WS_BYTES_PER_SEC",
            &mut self.ip_ws_bytes_per_sec,
        );
        set(
            &get,
            "TICKFORGE_IP_WS_BYTE_BURST",
            &mut self.ip_ws_byte_burst,
        );
    }

    /// Adds browser origins from `TICKFORGE_ALLOWED_ORIGINS` (comma-separated
    /// HTTP(S) origins) and an IP literal or localhost in `TICKFORGE_PUBLIC_WS`.
    /// A configured `TICKFORGE_WEB_PORT` or concrete `TICKFORGE_PUBLISH_IP`
    /// also adds the corresponding terminal origins.
    pub fn apply_origin_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        let mut add = |origin| {
            if !self.allowed_origins.contains(&origin) {
                self.allowed_origins.push(origin);
            }
        };
        let web_port = get("TICKFORGE_WEB_PORT")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&p| p != 0)
            .unwrap_or(DEFAULT_WEB_PORT);
        for host in LOCAL_TERMINAL_HOSTS {
            add(format_origin("http", host, Some(web_port)));
        }
        if let Some(ip) = get("TICKFORGE_PUBLISH_IP")
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
            .filter(|ip| !ip.is_unspecified())
        {
            let host = match ip {
                IpAddr::V4(ip) => ip.to_string(),
                IpAddr::V6(ip) => format!("[{ip}]"),
            };
            add(format_origin("http", &host, Some(web_port)));
        }
        if let Some(uri) = get("TICKFORGE_PUBLIC_WS").and_then(|s| s.trim().parse::<Uri>().ok()) {
            let terminal = origin_host(&uri)
                .filter(|(host, _)| host == "localhost" || ip_literal(host).is_some());
            if let (Some(scheme @ ("ws" | "wss")), Some((host, port))) =
                (uri.scheme_str(), terminal)
            {
                let scheme = if scheme == "ws" { "http" } else { "https" };
                add(format_origin(scheme, &host, port));
                add(format_origin(scheme, &host, Some(web_port)));
            }
        }
        if let Some(raw) = get("TICKFORGE_ALLOWED_ORIGINS") {
            for value in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(origin) = explicit_origin(value) {
                    add(origin);
                } else {
                    tracing::warn!("invalid origin in TICKFORGE_ALLOWED_ORIGINS");
                }
            }
        }
    }

    /// Overrides the risk limits, the default STP mode and the account
    /// settings from `get` (the
    /// process environment in the binary): see [`RISK_ENV`]. Numbers are
    /// non-negative integers (`0` disables a limit). An opening reference
    /// price must be positive and at most `max_price`; its collar is a positive
    /// number of basis points. The STP mode is `none`,
    /// `cancel_newest`, `cancel_oldest` or `cancel_both`. Invalid values are
    /// logged and keep the current setting.
    pub fn apply_risk_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        fn num<T: std::str::FromStr + Default + PartialOrd>(
            key: &str,
            get: &impl Fn(&str) -> Option<String>,
            into: &mut T,
        ) {
            let Some(raw) = get(key) else { return };
            match raw.trim().parse::<T>() {
                Ok(v) if v >= T::default() => *into = v,
                _ => tracing::warn!(key, value = %raw, "invalid value, keeping the default"),
            }
        }
        let r = &mut self.risk;
        num(RISK_ENV[0], &get, &mut r.max_order_size);
        num(RISK_ENV[1], &get, &mut r.max_notional);
        num(RISK_ENV[2], &get, &mut r.price_band_bps);
        num(RISK_ENV[3], &get, &mut r.price_band_ticks);
        num(RISK_ENV[4], &get, &mut r.max_position);
        num(RISK_ENV[6], &get, &mut self.max_accounts_per_ip);
        let mut idle = self.account_idle.as_secs();
        num(RISK_ENV[7], &get, &mut idle);
        self.account_idle = Duration::from_secs(idle);
        num(RISK_ENV[8], &get, &mut r.reference_trade_ttl_s);
        let key = RISK_ENV[9];
        if let Some(raw) = get(key) {
            match raw.trim().parse::<i64>() {
                Ok(price) if self.check_price(price).is_ok() => {
                    self.risk.reference_price = Some(price);
                }
                _ => tracing::warn!(key, value = %raw, "invalid value, keeping the default"),
            }
        }
        let key = RISK_ENV[10];
        if let Some(raw) = get(key) {
            match raw.trim().parse::<u32>() {
                Ok(bps) if bps > 0 => self.risk.reference_collar_bps = bps,
                _ => tracing::warn!(key, value = %raw, "invalid value, keeping the default"),
            }
        }
        if let Some(raw) = get(RISK_ENV[5]) {
            match parse_stp(raw.trim()) {
                Some(m) => self.default_stp = m,
                None => {
                    tracing::warn!(key = RISK_ENV[5], value = %raw, "invalid value, keeping the default")
                }
            }
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.risk.validate()?;
        if let Some(price) = self.risk.reference_price.filter(|&p| p > self.max_price) {
            return Err(format!(
                "reference_price must be <= max_price ({}) (got {price})",
                self.max_price
            ));
        }
        Ok(())
    }

    fn check_qty(&self, qty: i64) -> Result<Qty, Reason> {
        if qty <= 0 {
            Err(Reason::InvalidQty)
        } else if qty > self.max_order_qty {
            Err(Reason::QtyTooLarge)
        } else {
            Ok(Qty(qty))
        }
    }

    fn check_price(&self, price: i64) -> Result<Price, Reason> {
        if price <= 0 {
            Err(Reason::InvalidPrice)
        } else if price > self.max_price {
            Err(Reason::PriceOutOfRange)
        } else {
            Ok(Price(price))
        }
    }

    /// `stp: None` takes `default_stp`.
    pub(crate) fn validate_new(
        &self,
        req: &NewOrderReq,
        stp: Option<StpMode>,
    ) -> Result<Request, Reason> {
        let qty = self.check_qty(req.qty)?;
        let kind = match (req.order_type, req.price) {
            (OrderType::Limit, Some(p)) => OrderKind::Limit {
                price: self.check_price(p)?,
            },
            (OrderType::Limit, None) => return Err(Reason::MissingPrice),
            (OrderType::Market, None) => OrderKind::Market,
            (OrderType::Market, Some(_)) => return Err(Reason::UnexpectedPrice),
        };
        Ok(Request::New {
            client_order_id: req.client_order_id,
            side: req.side,
            kind,
            qty,
            stp: stp.unwrap_or(self.default_stp),
        })
    }

    pub(crate) fn validate_amend(&self, req: &AmendReq) -> Result<Request, Reason> {
        let qty = self.check_qty(req.qty)?;
        let price = req.price.map(|p| self.check_price(p)).transpose()?;
        Ok(Request::Amend {
            order_id: req.order_id,
            price,
            qty,
        })
    }
}

fn explicit_origin(value: &str) -> Option<String> {
    let uri = value.parse::<Uri>().ok()?;
    let scheme @ ("http" | "https") = uri.scheme_str()? else {
        return None;
    };
    if uri.path() != "/" || uri.query().is_some() || value.contains('#') {
        return None;
    }
    let (host, port) = origin_host(&uri)?;
    Some(format_origin(scheme, &host, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Side;

    #[test]
    fn origin_env_adds_exact_origins_for_the_configured_web_port() {
        let mut c = GatewayConfig::default();
        c.apply_origin_env(|k| {
            Some(
                match k {
                    "TICKFORGE_WEB_PORT" => "3100",
                    "TICKFORGE_PUBLISH_IP" => "192.0.2.10",
                    "TICKFORGE_PUBLIC_WS" => "wss://192.0.2.11:443/ws?x=1",
                    "TICKFORGE_ALLOWED_ORIGINS" => {
                        "https://terminal.example.test/, *, null, https://bad.example.test/path"
                    }
                    _ => return None,
                }
                .to_owned(),
            )
        });
        for allowed in [
            "http://localhost:3000",
            "http://localhost:3100",
            "http://192.0.2.10:3100",
            "https://192.0.2.11",
            "https://192.0.2.11:3100",
            "https://terminal.example.test",
        ] {
            assert!(c.allowed_origins.iter().any(|origin| origin == allowed));
        }
        assert_eq!(c.allowed_origins.len(), 10);
    }

    fn new(order_type: OrderType, price: Option<i64>, qty: i64) -> NewOrderReq {
        NewOrderReq {
            client_order_id: 1,
            side: Side::Buy,
            order_type,
            price,
            qty,
        }
    }

    #[test]
    fn risk_env_overrides_and_ignores_garbage() {
        let mut c = GatewayConfig::default();
        let env = |k: &str| {
            Some(
                match k {
                    "TICKFORGE_RISK_MAX_ORDER_SIZE" => "500",
                    "TICKFORGE_RISK_MAX_NOTIONAL" => "-1",
                    "TICKFORGE_RISK_PRICE_BAND_BPS" => " 0 ",
                    "TICKFORGE_RISK_PRICE_BAND_TICKS" => "x",
                    "TICKFORGE_RISK_REFERENCE_TRADE_TTL_S" => "15",
                    "TICKFORGE_RISK_MAX_POSITION" => "0",
                    "TICKFORGE_STP_DEFAULT" => "cancel_oldest",
                    _ => return None,
                }
                .to_owned(),
            )
        };
        c.apply_risk_env(env);
        let d = RiskConfig::default();
        assert_eq!(c.risk.max_order_size, 500);
        assert_eq!(c.risk.max_notional, d.max_notional);
        assert_eq!(c.risk.price_band_bps, 0);
        assert_eq!(c.risk.price_band_ticks, d.price_band_ticks);
        assert_eq!(c.risk.reference_trade_ttl_s, 15);
        assert_eq!(c.risk.max_position, 0);
        assert_eq!(c.default_stp, StpMode::CancelOldest);
        c.apply_risk_env(|k| (k == RISK_ENV[5]).then(|| "bogus".to_owned()));
        assert_eq!(c.default_stp, StpMode::CancelOldest);
    }

    #[test]
    fn risk_reference_price_env_accepts_only_positive_ticks() {
        let mut c = GatewayConfig::default();
        assert_eq!(c.risk.reference_price, None);
        c.apply_risk_env(|k| (k == "TICKFORGE_RISK_REFERENCE_PRICE").then(|| " 10000 ".to_owned()));
        assert_eq!(c.risk.reference_price, Some(10_000));
        for invalid in ["0", "-1", "garbage"] {
            c.apply_risk_env(|k| {
                (k == "TICKFORGE_RISK_REFERENCE_PRICE").then(|| invalid.to_owned())
            });
            assert_eq!(c.risk.reference_price, Some(10_000));
        }
        c.risk.reference_price = Some(0);
        assert!(c.risk.validate().is_err());
    }

    #[test]
    fn risk_reference_collar_env_accepts_only_positive_bps() {
        let key = "TICKFORGE_RISK_REFERENCE_COLLAR_BPS";
        assert!(RISK_ENV.contains(&key));
        let mut c = GatewayConfig::default();
        assert_eq!(c.risk.reference_collar_bps, 2_000);
        c.apply_risk_env(|k| (k == key).then(|| " 1500 ".to_owned()));
        assert_eq!(c.risk.reference_collar_bps, 1_500);
        c.apply_risk_env(|k| (k == key).then(|| "10000".to_owned()));
        assert_eq!(c.risk.reference_collar_bps, 10_000);
        c.risk.reference_collar_bps = 1_500;
        for invalid in ["0", "-1", "10001", "", "garbage"] {
            c.apply_risk_env(|k| (k == key).then(|| invalid.to_owned()));
            assert_eq!(c.risk.reference_collar_bps, 1_500);
        }
        for invalid in [0, 10_001] {
            c.risk.reference_collar_bps = invalid;
            let error = c.risk.validate().expect_err("collar out of range");
            assert!(error.contains("reference_collar_bps"));
        }
        c.risk.reference_collar_bps = 10_000;
        assert!(c.risk.validate().is_ok());
    }

    #[tokio::test]
    async fn reference_price_above_max_price_is_rejected() {
        let mut c = GatewayConfig {
            max_price: 10_000,
            ..GatewayConfig::default()
        };
        c.apply_risk_env(|k| (k == RISK_ENV[9]).then(|| "10000".to_owned()));
        assert_eq!(c.risk.reference_price, Some(10_000));
        c.apply_risk_env(|k| (k == RISK_ENV[9]).then(|| "10001".to_owned()));
        assert_eq!(c.risk.reference_price, Some(10_000));

        c.risk.reference_price = Some(10_001);
        let error = crate::Gateway::start(c).expect_err("reference exceeds max_price");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("reference_price"));
    }

    #[test]
    fn validation_rejects_bad_orders() {
        let c = GatewayConfig::default();
        let v = |r| c.validate_new(&r, None).err();
        assert_eq!(
            v(new(OrderType::Limit, Some(10), 0)),
            Some(Reason::InvalidQty)
        );
        assert_eq!(
            v(new(OrderType::Limit, Some(10), -3)),
            Some(Reason::InvalidQty)
        );
        assert_eq!(
            v(new(OrderType::Limit, Some(10), c.max_order_qty + 1)),
            Some(Reason::QtyTooLarge)
        );
        assert_eq!(
            v(new(OrderType::Limit, Some(0), 1)),
            Some(Reason::InvalidPrice)
        );
        assert_eq!(
            v(new(OrderType::Limit, Some(c.max_price + 1), 1)),
            Some(Reason::PriceOutOfRange)
        );
        assert_eq!(
            v(new(OrderType::Limit, None, 1)),
            Some(Reason::MissingPrice)
        );
        assert_eq!(
            v(new(OrderType::Market, Some(5), 1)),
            Some(Reason::UnexpectedPrice)
        );
        assert!(c
            .validate_new(&new(OrderType::Market, None, 1), None)
            .is_ok());
        let Ok(Request::New { stp, .. }) =
            c.validate_new(&new(OrderType::Market, None, 1), Some(StpMode::CancelBoth))
        else {
            panic!("valid")
        };
        assert_eq!(stp, StpMode::CancelBoth);
        assert!(c
            .validate_amend(&AmendReq {
                order_id: 1,
                price: Some(-1),
                qty: 1
            })
            .is_err());
    }
}
