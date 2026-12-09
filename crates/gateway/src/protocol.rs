//! Wire protocol of the gateway. See `docs/PROTOCOL.md` for the full contract.
//!
//! Two encodings share the payload structs:
//! - JSON (`/ws`, REST): [`ClientMsg`] in, [`ServerMsg`] out, both tagged by a
//!   `"type"` field.
//! - Binary (`/ws/bin`): postcard-encoded [`BinClientMsg`] in, [`BinServerMsg`]
//!   out. Order entry and execution reports only; no market data.
//!
//! Payload structs never use `skip_serializing_if` or other map-only serde
//! features, so the same struct encodes in both formats.

use engine::Side;
use serde::{Deserialize, Serialize};

/// How an order is priced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    /// Needs `price`; any unfilled remainder rests.
    Limit,
    /// Must not carry `price`; any unfilled remainder is cancelled.
    Market,
}

/// Submit a new order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewOrderReq {
    /// Chosen by the client and echoed on every report about this order.
    pub client_order_id: u64,
    pub side: Side,
    pub order_type: OrderType,
    /// Limit price in ticks; required for limit orders, forbidden for market orders.
    pub price: Option<i64>,
    /// Quantity in lots.
    pub qty: i64,
}

/// Self-trade prevention mode of an order (the engine's type): what happens
/// when it would trade against a resting order of the same account. Wire
/// names: `none`, `cancel_newest`, `cancel_oldest`, `cancel_both`.
pub use engine::StpMode;

/// `new_order` as sent on `/ws` (JSON) and `POST /orders`: [`NewOrderReq`]
/// plus an optional self-trade prevention mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewOrderMsg {
    #[serde(flatten)]
    pub order: NewOrderReq,
    /// `None` (field absent or `null`) uses the gateway's `default_stp`.
    #[serde(default)]
    pub stp: Option<StpMode>,
}

impl From<NewOrderReq> for NewOrderMsg {
    fn from(order: NewOrderReq) -> Self {
        Self { order, stp: None }
    }
}

/// Cancel a resting order owned by the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelReq {
    /// Gateway-assigned id from the order's `ack`.
    pub order_id: u64,
}

/// Change the price and/or open quantity of a resting order owned by the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmendReq {
    pub order_id: u64,
    /// New limit price; `None` keeps the current price.
    pub price: Option<i64>,
    /// New open (remaining) quantity.
    pub qty: i64,
}

/// Body of `PATCH /orders/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmendBody {
    pub price: Option<i64>,
    pub qty: i64,
}

/// Start (or restart) the market-data stream on this socket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeReq {
    /// Conflation interval in milliseconds; `None` means raw (every delta).
    #[serde(default)]
    pub conflate_ms: Option<u64>,
}

/// JSON client-to-server message (`/ws`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    NewOrder(NewOrderMsg),
    Cancel(CancelReq),
    Amend(AmendReq),
    Subscribe(SubscribeReq),
    Unsubscribe,
    /// Ask for a full book snapshot; on a subscribed socket the stream resumes
    /// right after it.
    Snapshot,
    Ping,
}

/// Binary client-to-server message (`/ws/bin`, postcard).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinClientMsg {
    NewOrder(NewOrderReq),
    Cancel(CancelReq),
    Amend(AmendReq),
    Ping,
    /// A new order with an explicit self-trade prevention mode. (A plain
    /// `NewOrder` uses the gateway's `default_stp`.) Appended last so the
    /// postcard indices of the other variants are unchanged.
    NewOrderStp(NewOrderReq, StpMode),
}

/// What an execution report says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    /// The engine accepted the new order.
    Ack,
    /// A trade filled the order completely.
    Fill,
    /// A trade filled part of the order; `leaves_qty` is still open.
    PartialFill,
    /// The order left the book unfilled (user cancel, or a market order out of liquidity).
    Cancelled,
    /// The request was refused; nothing changed.
    Rejected,
    /// An amend was applied.
    Amended,
}

/// Why a request was rejected or an order cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    // Cancel reasons.
    UserRequested,
    NoLiquidity,
    // Gateway validation.
    InvalidQty,
    InvalidPrice,
    MissingPrice,
    UnexpectedPrice,
    QtyTooLarge,
    PriceOutOfRange,
    /// No live order with this id is owned by the sender.
    UnknownOrder,
    RateLimited,
    /// The gateway's command queue is full; retry later.
    Overloaded,
    /// The owner already has `max_open_orders` live orders.
    TooManyOrders,
    ShuttingDown,
    // Engine rejects that can still happen after gateway validation.
    DuplicateId,
    // Pre-trade risk (appended: postcard encodes variants by index).
    /// Order (or amend) quantity above the risk limit `max_order_size`.
    MaxOrderSize,
    /// Quantity times price above `max_notional`.
    MaxNotional,
    /// Price (or a market order's estimated sweep) outside the price band.
    PriceBand,
    /// Could take the account's long or short exposure past `max_position`.
    PositionLimit,
    /// Cancel reason: self-trade prevention removed the order.
    SelfTrade,
}

impl Reason {
    /// Every reason, in declaration order (`ALL[r as usize] == r`).
    pub const ALL: [Reason; 19] = [
        Reason::UserRequested,
        Reason::NoLiquidity,
        Reason::InvalidQty,
        Reason::InvalidPrice,
        Reason::MissingPrice,
        Reason::UnexpectedPrice,
        Reason::QtyTooLarge,
        Reason::PriceOutOfRange,
        Reason::UnknownOrder,
        Reason::RateLimited,
        Reason::Overloaded,
        Reason::TooManyOrders,
        Reason::ShuttingDown,
        Reason::DuplicateId,
        Reason::MaxOrderSize,
        Reason::MaxNotional,
        Reason::PriceBand,
        Reason::PositionLimit,
        Reason::SelfTrade,
    ];

    /// Reasons that come from the pre-trade risk checks.
    pub const RISK: [Reason; 4] = [
        Reason::MaxOrderSize,
        Reason::MaxNotional,
        Reason::PriceBand,
        Reason::PositionLimit,
    ];

    /// A reason on `cancelled` reports, not a reject.
    #[must_use]
    pub const fn is_cancel(self) -> bool {
        matches!(
            self,
            Reason::UserRequested | Reason::NoLiquidity | Reason::SelfTrade
        )
    }

    /// The wire name (same as the JSON encoding).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Reason::UserRequested => "user_requested",
            Reason::NoLiquidity => "no_liquidity",
            Reason::InvalidQty => "invalid_qty",
            Reason::InvalidPrice => "invalid_price",
            Reason::MissingPrice => "missing_price",
            Reason::UnexpectedPrice => "unexpected_price",
            Reason::QtyTooLarge => "qty_too_large",
            Reason::PriceOutOfRange => "price_out_of_range",
            Reason::UnknownOrder => "unknown_order",
            Reason::RateLimited => "rate_limited",
            Reason::Overloaded => "overloaded",
            Reason::TooManyOrders => "too_many_orders",
            Reason::ShuttingDown => "shutting_down",
            Reason::DuplicateId => "duplicate_id",
            Reason::MaxOrderSize => "max_order_size",
            Reason::MaxNotional => "max_notional",
            Reason::PriceBand => "price_band",
            Reason::PositionLimit => "position_limit",
            Reason::SelfTrade => "self_trade",
        }
    }
}

/// Execution report sent to the owner of an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecReport {
    pub kind: ReportKind,
    /// Gateway-assigned order id; `None` only for a new order rejected before
    /// an id was assigned.
    pub order_id: Option<u64>,
    /// The client's id for the order (0 when unknown, e.g. cancel of an unknown order).
    pub client_order_id: u64,
    pub side: Option<Side>,
    /// Limit price for ack/amended/cancelled, trade price for fills.
    pub price: Option<i64>,
    /// Quantity filled by this report (fills only, else 0).
    pub last_qty: i64,
    /// Quantity still open after this report.
    pub leaves_qty: i64,
    pub reason: Option<Reason>,
    /// Engine sequence number of the command that produced it; 0 for gateway-local rejects.
    pub engine_seq: u64,
}

impl ExecReport {
    /// A gateway-local reject.
    #[must_use]
    pub const fn rejected(order_id: Option<u64>, client_order_id: u64, reason: Reason) -> Self {
        Self {
            kind: ReportKind::Rejected,
            order_id,
            client_order_id,
            side: None,
            price: None,
            last_qty: 0,
            leaves_qty: 0,
            reason: Some(reason),
            engine_seq: 0,
        }
    }
}

/// One aggregated price level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub price: i64,
    pub qty: i64,
}

/// Full (or depth-limited) L2 book as of feed sequence `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BookSnapshot {
    /// Last feed sequence number reflected in this book. Apply only messages
    /// with `seq > this`.
    pub seq: u64,
    /// Last engine sequence number reflected in this book.
    pub engine_seq: u64,
    /// Best (highest) first.
    pub bids: Vec<Level>,
    /// Best (lowest) first.
    pub asks: Vec<Level>,
}

/// New aggregate quantity at one level; `qty == 0` removes the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookDelta {
    pub seq: u64,
    pub engine_seq: u64,
    pub side: Side,
    pub price: i64,
    pub qty: i64,
}

/// A public trade print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeMsg {
    pub seq: u64,
    pub engine_seq: u64,
    pub price: i64,
    pub qty: i64,
    /// Side of the incoming (taker) order.
    pub aggressor: Side,
}

/// Latest quantity of a level changed during a conflation interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelUpdate {
    pub side: Side,
    pub price: i64,
    pub qty: i64,
}

/// Everything that happened on the feed in `from_seq..=seq`, conflated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflatedMsg {
    /// First feed sequence covered. A client must have applied exactly
    /// `from_seq - 1` before applying this message.
    pub from_seq: u64,
    /// Last feed sequence covered.
    pub seq: u64,
    pub engine_seq: u64,
    /// At most one entry per (side, price): its quantity at the end of the interval.
    pub levels: Vec<LevelUpdate>,
    /// Trades of the interval in order, capped; see `trades_omitted`.
    pub trades: Vec<TradeMsg>,
    /// Trades of the interval not listed because of the cap.
    pub trades_omitted: u64,
}

/// Machine-readable error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Not valid JSON / postcard, or not a known message.
    Malformed,
    /// Message larger than the gateway's application limit.
    TooLarge,
    RateLimited,
    /// The gateway-wide market-data subscriber cap is reached.
    SubscriptionLimit,
    /// The gateway-wide or per-IP WebSocket connection cap is reached.
    ConnectionLimit,
    /// Missing, unknown or expired REST session token.
    Unauthorized,
    /// The message is not available on this endpoint (e.g. text on `/ws/bin`).
    Unsupported,
    ShuttingDown,
    /// The per-IP account cap is reached (`POST /accounts`, or a session that
    /// would need an ephemeral account).
    AccountLimit,
}

/// An error about a client message; the connection stays open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorMsg {
    pub code: ErrorCode,
    pub message: String,
}

/// JSON server-to-client message (`/ws`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    ExecReport(ExecReport),
    Snapshot(BookSnapshot),
    Delta(BookDelta),
    Trade(TradeMsg),
    Conflated(ConflatedMsg),
    Unsubscribed,
    Error(ErrorMsg),
    Pong,
}

/// Binary server-to-client message (`/ws/bin`, postcard).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinServerMsg {
    ExecReport(ExecReport),
    Error(ErrorMsg),
    Pong,
}

/// Response body of the REST order endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderResponse {
    /// Reports produced by the request, in order (e.g. `ack`, then `fill`s).
    pub reports: Vec<ExecReport>,
}

/// Body of `POST /accounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountResponse {
    /// Bind sessions with it: `/ws?account_key=<key>`, `/ws/bin?account_key=<key>`
    /// or `POST /session {"account_key": "<key>"}`. Keep it secret.
    pub account_key: String,
    /// The account expires after this many seconds without a bound session.
    pub idle_timeout_s: u64,
}

/// Optional body of `POST /session`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRequest {
    /// Trade on this named account; absent: an ephemeral account for the session.
    #[serde(default)]
    pub account_key: Option<String>,
}

/// Body of `POST /session` (response).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResponse {
    /// Send as `Authorization: Bearer <token>` on the order endpoints.
    pub token: String,
    /// The session expires after this many seconds without a request.
    pub idle_timeout_s: u64,
}

/// Latency percentiles in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: u64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub max_us: f64,
}

/// One bucket of a latency histogram: samples with `lo_us <= latency < hi_us`.
///
/// Buckets are log2 spaced, [`LATENCY_BUCKETS_PER_OCTAVE`] per doubling:
/// bucket `i` spans `2^(i/5)` to `2^((i+1)/5)` nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatencyBucket {
    pub index: u32,
    pub lo_us: f64,
    pub hi_us: f64,
    pub count: u64,
}

/// Buckets per doubling of latency in [`LatencyHistogram`].
pub const LATENCY_BUCKETS_PER_OCTAVE: u32 = 5;

/// One rank of the percentile ladder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyRank {
    /// `p50`, `p90`, `p99`, `p99.9`, `p99.99` or `max`.
    pub label: String,
    /// The quantile, 0 to 1 (`1` for `max`).
    pub quantile: f64,
    pub us: f64,
    /// Samples slower than `us`.
    pub slower: u64,
}

/// A latency histogram with its percentile ladder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyHistogram {
    pub count: u64,
    pub min_us: f64,
    pub mean_us: f64,
    /// Non-empty buckets only, in increasing latency order.
    pub buckets: Vec<LatencyBucket>,
    /// Empty when `count` is 0.
    pub ladder: Vec<LatencyRank>,
}

/// Percentiles of one second.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatencyPoint {
    /// End of the second, milliseconds since the Unix epoch.
    pub t_ms: u64,
    pub count: u64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub max_us: f64,
}

/// Occupancy of one engine ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RingOccupancy {
    pub capacity: usize,
    /// Highest occupancy seen in the last second.
    pub peak_1s: usize,
    /// Highest occupancy seen since the gateway started.
    pub high_water: usize,
}

/// Both engine rings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rings {
    /// Gateway to engine (commands).
    pub inbound: RingOccupancy,
    /// Engine to gateway (events), as seen by the bridge.
    pub outbound: RingOccupancy,
}

/// Body of `GET /latency`: the latency lab's live data. Same t0 to t1
/// service time as `/stats` (see `docs/PROTOCOL.md`, "Latency and `/stats`").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyLab {
    pub buckets_per_octave: u32,
    /// Length of `window` in seconds.
    pub window_s: u64,
    /// The most recent completed window.
    pub window: LatencyHistogram,
    /// Number of `window` since the gateway started (0 before the first
    /// window completed). Consecutive windows differ by 1; a larger step
    /// means idle windows were skipped. 0 from gateways that do not number
    /// windows.
    #[serde(default)]
    pub window_index: u64,
    /// When this gateway process started, milliseconds since the Unix epoch:
    /// window numbers only compare within one value. 0 from gateways that do
    /// not report it.
    #[serde(default)]
    pub started_ms: u64,
    /// Every command since the gateway started.
    pub cumulative: LatencyHistogram,
    /// One point per second, oldest first, at most [`LATENCY_SERIES_LEN`].
    pub series: Vec<LatencyPoint>,
    pub rings: Rings,
    pub orders_per_sec: f64,
}

/// Seconds of history in [`LatencyLab::series`].
pub const LATENCY_SERIES_LEN: usize = 120;

/// Body of `GET /stats`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsResponse {
    /// Commands sent to the engine since start.
    pub commands_total: u64,
    /// Commands per second over the last sampling window (1 s).
    pub orders_per_sec: f64,
    /// Gateway accept (t0) to the command's last engine event (t1), every
    /// command since the gateway started.
    pub latency: LatencyStats,
    /// The same latency over the most recent completed window of
    /// `latency_window_s` seconds only (`count` 0 when that window was idle).
    pub latency_window: LatencyStats,
    /// Length of the `latency_window` window in seconds.
    pub latency_window_s: u64,
    /// Last market-data feed sequence number.
    pub feed_seq: u64,
    /// Last engine sequence number seen on the feed side.
    pub engine_seq: u64,
    pub connections: usize,
    pub md_subscribers: usize,
    /// Rejected requests since start, by reason (every reject reason, zeros
    /// included). Absent in responses of older gateways.
    #[serde(default)]
    pub rejects: std::collections::BTreeMap<String, u64>,
    /// Last engine command the input journal has handed to the operating
    /// system, which a crash of the process does not lose. Absent without a
    /// journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_written_seq: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_lab_reads_a_response_without_window_numbers() {
        let old = r#"{"buckets_per_octave":5,"window_s":10,
            "window":{"count":0,"min_us":0.0,"mean_us":0.0,"buckets":[],"ladder":[]},
            "cumulative":{"count":0,"min_us":0.0,"mean_us":0.0,"buckets":[],"ladder":[]},
            "series":[],
            "rings":{"inbound":{"capacity":2,"peak_1s":0,"high_water":0},
                     "outbound":{"capacity":2,"peak_1s":0,"high_water":0}},
            "orders_per_sec":0.0}"#;
        let lab: LatencyLab = serde_json::from_str(old).expect("older /latency body");
        assert_eq!((lab.window_index, lab.started_ms), (0, 0));
    }

    #[test]
    fn reason_names_match_the_wire_and_the_index() {
        for (i, r) in Reason::ALL.into_iter().enumerate() {
            assert_eq!(r as usize, i);
            assert_eq!(
                serde_json::to_string(&r).unwrap(),
                format!("\"{}\"", r.as_str())
            );
        }
    }

    #[test]
    fn client_json_uses_type_tag() {
        let msg: ClientMsg = serde_json::from_str(
            r#"{"type":"new_order","client_order_id":7,"side":"buy","order_type":"limit","price":100,"qty":5}"#,
        )
        .unwrap();
        assert_eq!(
            msg,
            ClientMsg::NewOrder(NewOrderMsg {
                order: NewOrderReq {
                    client_order_id: 7,
                    side: Side::Buy,
                    order_type: OrderType::Limit,
                    price: Some(100),
                    qty: 5,
                },
                stp: None,
            })
        );
        let stp: ClientMsg = serde_json::from_str(
            r#"{"type":"new_order","client_order_id":8,"side":"sell","order_type":"market","qty":2,"stp":"cancel_both"}"#,
        )
        .unwrap();
        let ClientMsg::NewOrder(m) = stp else {
            panic!("{stp:?}")
        };
        assert_eq!(m.stp, Some(StpMode::CancelBoth));
        assert_eq!(m.order.price, None);
        let back = serde_json::to_value(stp).unwrap();
        assert_eq!(back["stp"], "cancel_both");
        assert_eq!(back["type"], "new_order");
        let sub: ClientMsg = serde_json::from_str(r#"{"type":"subscribe"}"#).unwrap();
        assert_eq!(
            sub,
            ClientMsg::Subscribe(SubscribeReq { conflate_ms: None })
        );
        let snap: ClientMsg = serde_json::from_str(r#"{"type":"snapshot"}"#).unwrap();
        assert_eq!(snap, ClientMsg::Snapshot);
    }

    #[test]
    fn binary_messages_round_trip_through_postcard() {
        let msg = BinClientMsg::NewOrder(NewOrderReq {
            client_order_id: 1,
            side: Side::Sell,
            order_type: OrderType::Market,
            price: None,
            qty: 3,
        });
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert_eq!(postcard::from_bytes::<BinClientMsg>(&bytes).unwrap(), msg);
        // Existing variants keep their index: NewOrder is still 0.
        assert_eq!(bytes[0], 0);
        let stp = BinClientMsg::NewOrderStp(
            NewOrderReq {
                client_order_id: 2,
                side: Side::Buy,
                order_type: OrderType::Limit,
                price: Some(10),
                qty: 1,
            },
            StpMode::CancelOldest,
        );
        let bytes = postcard::to_allocvec(&stp).unwrap();
        assert_eq!(postcard::from_bytes::<BinClientMsg>(&bytes).unwrap(), stp);

        let out = BinServerMsg::ExecReport(ExecReport::rejected(Some(4), 1, Reason::Overloaded));
        let bytes = postcard::to_allocvec(&out).unwrap();
        assert!(bytes.len() < 32, "compact: {} bytes", bytes.len());
        assert_eq!(postcard::from_bytes::<BinServerMsg>(&bytes).unwrap(), out);
    }
}
