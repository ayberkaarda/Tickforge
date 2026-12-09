//! Single-symbol limit order books with a price-time priority matcher.
//!
//! Two implementations with identical semantics live here:
//!
//! - [`BaselineBook`]: one `BTreeMap<Price, Level>` per side, each level a
//!   `VecDeque`. Simple, obviously correct, and the reference model for
//!   differential tests (ADR 0001).
//! - [`DenseBook`]: a dense tick-indexed level array around the mid price with
//!   cached best prices, a slab of order nodes linked per level, and a pre-sized
//!   FxHash id index. No allocation on the hot path after warm-up (ADR 0003).
//!
//! Both implement [`Book`], so the runtime, the gateway and the tests can run
//! either. [`OrderBook`] names the one the runtime uses by default.
//!
//! The two books must produce byte-identical event streams for every command
//! sequence; the determinism and differential tests enforce that.

mod baseline;
mod dense;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::messages::{Command, Event, RejectReason};
use crate::types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};

pub use baseline::BaselineBook;
pub use dense::{DenseBook, DenseConfig};

/// The book the runtime uses by default: the optimised [`DenseBook`].
pub type OrderBook = DenseBook;

/// Aggregate view of one price level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LevelView {
    pub price: Price,
    pub qty: Qty,
    pub orders: usize,
}

/// Top-of-book levels per side, best price first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Depth {
    pub bids: Vec<LevelView>,
    pub asks: Vec<LevelView>,
}

/// A live resting order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OrderView {
    pub id: OrderId,
    pub side: Side,
    pub price: Price,
    pub qty: Qty,
}

/// A resting order with everything needed to rebuild it: what a book
/// snapshot holds per order (see [`Book::resting_orders`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RestingOrder {
    pub id: OrderId,
    pub side: Side,
    pub price: Price,
    /// Open (remaining) quantity.
    pub qty: Qty,
    pub account: AccountId,
    /// The order's own self-trade mode; it applies if the order is amended
    /// into a crossing price.
    pub stp: StpMode,
}

/// Description of a broken book invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvariantViolation(pub String);

impl fmt::Display for InvariantViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvariantViolation {}

/// Input bounds enforced on every `NewOrder` and `Amend`.
///
/// Orders outside these bounds are rejected before they touch the book. Level
/// totals are additionally guarded with checked arithmetic, so even permissive
/// limits cannot make an aggregate quantity wrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Limits {
    /// Largest accepted order quantity, in lots.
    pub max_qty: Qty,
    /// Largest accepted limit price, in ticks.
    pub max_price: Price,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_qty: Qty(1_000_000_000_000),
            max_price: Price(1_000_000_000_000),
        }
    }
}

impl Limits {
    /// Validate a quantity and an optional limit price.
    pub(crate) fn check(&self, qty: Qty, price: Option<Price>) -> Result<(), RejectReason> {
        if !qty.is_positive() {
            return Err(RejectReason::NonPositiveQty);
        }
        if qty > self.max_qty {
            return Err(RejectReason::QtyTooLarge);
        }
        match price {
            Some(p) if p.0 <= 0 => Err(RejectReason::NonPositivePrice),
            Some(p) if p > self.max_price => Err(RejectReason::PriceOutOfRange),
            _ => Ok(()),
        }
    }
}

/// A single-symbol order book and matching engine.
///
/// Implementations are pure and deterministic: no clock, no randomness, and the
/// events produced depend only on the command sequence. Every implementation
/// must produce exactly the same events as [`BaselineBook`].
pub trait Book: fmt::Debug {
    /// An empty book enforcing the given input limits.
    fn with_limits(limits: Limits) -> Self
    where
        Self: Sized;

    /// The input limits this book enforces.
    fn limits(&self) -> Limits;

    /// Apply one command and append the resulting events to `out`.
    fn process(&mut self, cmd: Command, out: &mut Vec<Event>);

    /// Highest bid level, if any.
    fn best_bid(&self) -> Option<LevelView>;

    /// Lowest ask level, if any.
    fn best_ask(&self) -> Option<LevelView>;

    /// Up to `levels` price levels per side, best price first.
    fn depth(&self, levels: usize) -> Depth;

    /// The live order with this id, if any.
    fn order(&self, id: OrderId) -> Option<OrderView>;

    /// Orders queued at one price level, in time priority (front first).
    fn queue(&self, side: Side, price: Price) -> Vec<OrderView>;

    /// Number of live resting orders.
    fn order_count(&self) -> usize;

    /// Every resting order in priority order: bids best price first, then asks
    /// best price first, each level front to back (time priority).
    ///
    /// This is the complete matching state of a book: two books with equal
    /// limits and equal `resting_orders()` produce the same events for every
    /// later command, whatever their implementation or internal layout.
    fn resting_orders(&self) -> Vec<RestingOrder>;

    /// A book holding exactly `orders`, which must be in the order
    /// [`Book::resting_orders`] returns them (as from a snapshot of any book
    /// implementation).
    ///
    /// The orders are entered as limit orders in that order: the book they
    /// came from was not crossed, so none of them matches, and entering each
    /// level front to back recreates its time priority.
    ///
    /// # Errors
    /// If an order is refused or would match (the input was not a valid,
    /// uncrossed book), or the rebuilt book does not list the same orders.
    fn from_resting(limits: Limits, orders: &[RestingOrder]) -> Result<Self, InvariantViolation>
    where
        Self: Sized,
    {
        let mut book = Self::with_limits(limits);
        let mut out = Vec::with_capacity(4);
        for o in orders {
            out.clear();
            book.process(
                Command::NewOrder {
                    id: o.id,
                    side: o.side,
                    kind: OrderKind::Limit { price: o.price },
                    qty: o.qty,
                    account: o.account,
                    stp: o.stp,
                },
                &mut out,
            );
            if let Some(bad) = out.iter().find(|e| {
                matches!(
                    e,
                    Event::Trade { .. } | Event::Rejected { .. } | Event::Cancelled { .. }
                )
            }) {
                return Err(InvariantViolation(format!(
                    "restoring order {} produced {bad:?}",
                    o.id.0
                )));
            }
        }
        if book.resting_orders() != orders {
            return Err(InvariantViolation(
                "restored book does not list the snapshot orders in the same order".into(),
            ));
        }
        book.check_invariants()?;
        Ok(book)
    }

    /// True when no order rests on either side.
    fn is_empty(&self) -> bool {
        self.order_count() == 0
    }

    /// Verify the structural invariants of the book.
    ///
    /// # Errors
    /// A description of the first broken invariant.
    fn check_invariants(&self) -> Result<(), InvariantViolation>;
}

/// Implements [`Book`] by forwarding to the inherent methods of the same name,
/// so callers do not need the trait in scope for the concrete types.
macro_rules! forward_book_impl {
    ($ty:ty) => {
        impl $crate::book::Book for $ty {
            fn with_limits(limits: $crate::book::Limits) -> Self {
                <$ty>::with_limits(limits)
            }
            fn limits(&self) -> $crate::book::Limits {
                <$ty>::limits(self)
            }
            fn process(
                &mut self,
                cmd: $crate::messages::Command,
                out: &mut Vec<$crate::messages::Event>,
            ) {
                <$ty>::process(self, cmd, out);
            }
            fn best_bid(&self) -> Option<$crate::book::LevelView> {
                <$ty>::best_bid(self)
            }
            fn best_ask(&self) -> Option<$crate::book::LevelView> {
                <$ty>::best_ask(self)
            }
            fn depth(&self, levels: usize) -> $crate::book::Depth {
                <$ty>::depth(self, levels)
            }
            fn order(&self, id: $crate::types::OrderId) -> Option<$crate::book::OrderView> {
                <$ty>::order(self, id)
            }
            fn queue(
                &self,
                side: $crate::types::Side,
                price: $crate::types::Price,
            ) -> Vec<$crate::book::OrderView> {
                <$ty>::queue(self, side, price)
            }
            fn order_count(&self) -> usize {
                <$ty>::order_count(self)
            }
            fn resting_orders(&self) -> Vec<$crate::book::RestingOrder> {
                <$ty>::resting_orders(self)
            }
            fn is_empty(&self) -> bool {
                <$ty>::is_empty(self)
            }
            fn check_invariants(&self) -> Result<(), $crate::book::InvariantViolation> {
                <$ty>::check_invariants(self)
            }
        }
    };
}

forward_book_impl!(BaselineBook);
forward_book_impl!(DenseBook);

fn reject(id: OrderId, reason: RejectReason, out: &mut Vec<Event>) {
    out.push(Event::Rejected { id, reason });
}
