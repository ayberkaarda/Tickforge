//! Tickforge matching engine.
//!
//! Single-threaded, synchronous and deterministic: the same sequence of
//! [`Command`]s always produces the same sequence of [`Event`]s. Prices and
//! quantities are integer ticks and lots; floating point never enters the book.
//!
//! Two books implement the [`Book`] trait with identical, strict price-time
//! priority semantics: [`BaselineBook`] (a `BTreeMap` of `VecDeque` levels, the
//! readable reference) and [`DenseBook`] (a dense tick-indexed level array with
//! cached best prices, a slab of intrusively linked order nodes and an FxHash id
//! index). [`OrderBook`] is the runtime default, currently [`DenseBook`].
//!
//! [`runtime`] runs the book on a dedicated thread behind SPSC rings with a
//! sequencer; [`replay`] and [`codec`] provide seeded command streams, a stable
//! binary log format and output hashing for determinism checks; [`journal`]
//! makes the engine durable with an input journal, snapshots and recovery.

pub mod book;
pub mod codec;
pub mod journal;
pub mod messages;
pub mod replay;
pub mod runtime;
pub mod types;

pub use book::{
    BaselineBook, Book, DenseBook, DenseConfig, Depth, InvariantViolation, LevelView, Limits,
    OrderBook, OrderView, RestingOrder,
};
pub use messages::{CancelReason, Command, Event, RejectReason};
pub use runtime::{
    spawn, spawn_engine, spawn_with, CommandSender, CommandTap, Engine, EngineConfig, EngineExit,
    EngineThread, EventReceiver, IdleStrategy, NoTap, SendError, SeqEvent, Sequencer,
};
pub use types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};
