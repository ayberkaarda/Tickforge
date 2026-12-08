//! Gateway settings and request validation.

use std::time::Duration;

use engine::{EngineConfig, OrderKind, Price, Qty};

use crate::protocol::{AmendReq, NewOrderReq, OrderType, Reason};

/// Every tunable limit of the gateway. [`Default`] is the production setting.
#[derive(Debug, Clone, Copy)]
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
    /// Most concurrent market-data subscriptions (one per socket).
    pub max_md_subscribers: usize,
    /// Application limit on one client message (WS text/binary or REST body).
    /// Larger messages get an error reply; the connection stays open.
    pub max_message_bytes: usize,
    /// Protocol limit on one WebSocket message. Larger ones close the socket.
    pub ws_hard_limit_bytes: usize,
    /// Sustained messages per second per connection.
    pub rate_per_sec: u32,
    /// Burst size of the per-connection token bucket.
    pub rate_burst: u32,
    /// Sustained requests per second per client IP, shared by every WebSocket
    /// message and REST request from that address.
    pub ip_rate_per_sec: u32,
    /// Burst size of the per-IP token bucket.
    pub ip_rate_burst: u32,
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
    /// Largest quantity a single order or amend may carry.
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
            max_md_subscribers: 256,
            max_message_bytes: 4096,
            ws_hard_limit_bytes: 1 << 20,
            rate_per_sec: 5_000,
            rate_burst: 10_000,
            ip_rate_per_sec: 20_000,
            ip_rate_burst: 40_000,
            snapshot_rate_per_sec: 10,
            snapshot_burst: 20,
            snapshot_max_depth: 1000,
            max_open_orders: 1000,
            rest_session_idle: Duration::from_secs(15 * 60),
            max_rest_sessions: 10_000,
            max_order_qty: 1_000_000,
            max_price: 1_000_000_000,
            conflate_ms_range: (10, 10_000),
            conflated_trade_cap: 512,
            rest_timeout: Duration::from_secs(5),
            bridge_busy_poll: Duration::ZERO,
            latency_log_period: Duration::from_secs(10),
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

impl GatewayConfig {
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

    pub(crate) fn validate_new(&self, req: &NewOrderReq) -> Result<Request, Reason> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Side;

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
    fn validation_rejects_bad_orders() {
        let c = GatewayConfig::default();
        let v = |r| c.validate_new(&r).err();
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
        assert!(c.validate_new(&new(OrderType::Market, None, 1)).is_ok());
        assert!(c
            .validate_amend(&AmendReq {
                order_id: 1,
                price: Some(-1),
                qty: 1
            })
            .is_err());
    }
}
