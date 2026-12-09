//! Inbound commands and outbound events of the matching engine.

use serde::{Deserialize, Serialize};

use crate::types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};

/// A request processed by [`crate::OrderBook::process`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Submit a new limit or market order.
    ///
    /// `account` and `stp` drive self-trade prevention (ADR 0004). Both default
    /// when absent from serialised input; `StpMode::None` keeps plain matching.
    NewOrder {
        id: OrderId,
        side: Side,
        kind: OrderKind,
        qty: Qty,
        #[serde(default)]
        account: AccountId,
        #[serde(default)]
        stp: StpMode,
    },
    /// Cancel a resting order.
    Cancel { id: OrderId },
    /// Change the price and/or open quantity of a resting order.
    ///
    /// `new_qty` is the new open (remaining) quantity. Reducing it at the same
    /// price keeps queue priority; increasing it or changing the price re-queues
    /// the order at the tail, and a new price that crosses the book matches like a
    /// new aggressive order.
    Amend {
        id: OrderId,
        new_price: Option<Price>,
        new_qty: Qty,
    },
}

/// Why a resting or incoming order left the book without being filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// The client asked for it.
    UserRequested,
    /// A market order found no more liquidity; its remainder is dropped.
    NoLiquidity,
    /// Self-trade prevention removed the order: a resting order under
    /// `CancelOldest`/`CancelBoth`, or the incoming order's remainder under
    /// `CancelNewest`/`CancelBoth` (ADR 0004).
    SelfTrade,
}

/// Why a command was refused without changing the book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// A live order already uses this id.
    DuplicateId,
    /// No live order has this id.
    UnknownId,
    /// Quantity must be strictly positive.
    NonPositiveQty,
    /// Limit price must be strictly positive.
    NonPositivePrice,
    /// Quantity exceeds [`crate::Limits::max_qty`], or resting it would overflow
    /// the aggregate quantity of its price level.
    QtyTooLarge,
    /// Limit price exceeds [`crate::Limits::max_price`].
    PriceOutOfRange,
}

/// An outcome emitted by the engine, in the exact order it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A new order passed validation and is about to match and/or rest.
    Accepted {
        id: OrderId,
        side: Side,
        kind: OrderKind,
        qty: Qty,
    },
    /// A match between a resting maker and an incoming taker, at the maker's price.
    Trade {
        maker_id: OrderId,
        taker_id: OrderId,
        price: Price,
        qty: Qty,
        aggressor: Side,
    },
    /// An order left the book (or never rested) with `remaining` unfilled.
    Cancelled {
        id: OrderId,
        remaining: Qty,
        reason: CancelReason,
    },
    /// A command was refused; the book is unchanged.
    Rejected { id: OrderId, reason: RejectReason },
    /// An amend was applied. Any trades and deltas it caused follow this event.
    Amended {
        id: OrderId,
        side: Side,
        price: Price,
        qty: Qty,
        priority_kept: bool,
    },
    /// New aggregate quantity at a price level; `qty == 0` means the level is gone.
    BookDelta { side: Side, price: Price, qty: Qty },
}
