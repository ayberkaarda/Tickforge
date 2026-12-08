//! Tickforge matching engine.
//!
//! Single-threaded, allocation-free on the hot path once warmed up. Prices and
//! quantities are integer ticks and lots; floating point never enters the book.

pub mod types;

pub use types::{OrderId, Price, Qty, Side};
