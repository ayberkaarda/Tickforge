//! Tickforge matching engine.
//!
//! Single-threaded, synchronous and deterministic: the same sequence of
//! [`Command`]s always produces the same sequence of [`Event`]s. Prices and
//! quantities are integer ticks and lots; floating point never enters the book.
//!
//! The baseline book keeps one `BTreeMap<Price, Level>` per side, each level a
//! FIFO queue with a cached aggregate quantity, and an order-id index for O(log n)
//! cancel lookup. Matching follows strict price-time priority.

pub mod book;
pub mod messages;
pub mod types;

pub use book::{Depth, InvariantViolation, LevelView, Limits, OrderBook, OrderView};
pub use messages::{CancelReason, Command, Event, RejectReason};
pub use types::{OrderId, OrderKind, Price, Qty, Side};
