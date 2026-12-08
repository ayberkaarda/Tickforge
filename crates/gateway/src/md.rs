//! Market-data side: the L2 mirror book, feed sequencing and fan-out.
//!
//! The bridge is the only writer. It applies engine `BookDelta`/`Trade` events
//! to the mirror and broadcasts them under one lock, each tagged with the next
//! feed sequence number. A subscriber takes its broadcast receiver and its
//! snapshot under the same lock, so the receiver holds exactly the messages with
//! `seq > snapshot.seq`: nothing is missed and nothing is applied twice.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use engine::Side;
use tokio::sync::broadcast;

use crate::protocol::{BookDelta, BookSnapshot, Level, ServerMsg, TradeMsg};

/// One feed message as carried on the broadcast channel (cheap to clone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdEvent {
    Delta(BookDelta),
    Trade(TradeMsg),
}

impl MdEvent {
    /// Feed sequence number.
    #[must_use]
    pub const fn seq(&self) -> u64 {
        match self {
            MdEvent::Delta(d) => d.seq,
            MdEvent::Trade(t) => t.seq,
        }
    }

    /// The JSON message for a raw subscriber.
    #[must_use]
    pub fn to_server_msg(self) -> ServerMsg {
        match self {
            MdEvent::Delta(d) => ServerMsg::Delta(d),
            MdEvent::Trade(t) => ServerMsg::Trade(t),
        }
    }
}

/// An engine market-data event before it gets a feed sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MdUpdate {
    Level {
        side: Side,
        price: i64,
        qty: i64,
    },
    Trade {
        price: i64,
        qty: i64,
        aggressor: Side,
    },
}

/// Aggregated L2 book: price -> total open quantity, per side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct L2Book {
    pub bids: BTreeMap<i64, i64>,
    pub asks: BTreeMap<i64, i64>,
}

impl L2Book {
    /// Sets a level; `qty <= 0` removes it.
    pub fn set(&mut self, side: Side, price: i64, qty: i64) {
        let map = match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };
        if qty > 0 {
            map.insert(price, qty);
        } else {
            map.remove(&price);
        }
    }

    /// Replaces the book with a snapshot's levels.
    pub fn load(&mut self, snap: &BookSnapshot) {
        self.bids = snap.bids.iter().map(|l| (l.price, l.qty)).collect();
        self.asks = snap.asks.iter().map(|l| (l.price, l.qty)).collect();
    }

    /// Best-first levels, at most `depth` per side.
    #[must_use]
    pub fn levels(&self, depth: usize) -> (Vec<Level>, Vec<Level>) {
        let level = |(&price, &qty): (&i64, &i64)| Level { price, qty };
        (
            self.bids.iter().rev().take(depth).map(level).collect(),
            self.asks.iter().take(depth).map(level).collect(),
        )
    }
}

#[derive(Debug)]
struct Inner {
    seq: u64,
    engine_seq: u64,
    book: L2Book,
    tx: broadcast::Sender<MdEvent>,
}

/// Shared market-data state.
#[derive(Debug)]
pub struct MarketData {
    inner: Mutex<Inner>,
}

impl MarketData {
    pub(crate) fn new(buffer: usize) -> Self {
        let (tx, _) = broadcast::channel(buffer.max(1));
        Self {
            inner: Mutex::new(Inner {
                seq: 0,
                engine_seq: 0,
                book: L2Book::default(),
                tx,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // The critical sections cannot leave the state half-updated in a way
        // that matters more than stopping the feed would, so recover.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies and broadcasts a batch of updates (bridge only).
    pub(crate) fn publish(&self, updates: &[(u64, MdUpdate)]) {
        if updates.is_empty() {
            return;
        }
        let mut inner = self.lock();
        for &(engine_seq, update) in updates {
            inner.seq += 1;
            inner.engine_seq = engine_seq;
            let seq = inner.seq;
            let event = match update {
                MdUpdate::Level { side, price, qty } => {
                    inner.book.set(side, price, qty);
                    MdEvent::Delta(BookDelta {
                        seq,
                        engine_seq,
                        side,
                        price,
                        qty,
                    })
                }
                MdUpdate::Trade {
                    price,
                    qty,
                    aggressor,
                } => MdEvent::Trade(TradeMsg {
                    seq,
                    engine_seq,
                    price,
                    qty,
                    aggressor,
                }),
            };
            // No receivers is fine: the feed still advances.
            let _ = inner.tx.send(event);
        }
    }

    fn snapshot_locked(inner: &Inner, depth: usize) -> BookSnapshot {
        let (bids, asks) = inner.book.levels(depth);
        BookSnapshot {
            seq: inner.seq,
            engine_seq: inner.engine_seq,
            bids,
            asks,
        }
    }

    /// The current book, at most `depth` levels per side.
    #[must_use]
    pub fn snapshot(&self, depth: usize) -> BookSnapshot {
        Self::snapshot_locked(&self.lock(), depth)
    }

    /// A snapshot (at most `depth` levels per side) plus a receiver
    /// positioned right after it.
    #[must_use]
    pub fn subscribe(&self, depth: usize) -> (broadcast::Receiver<MdEvent>, BookSnapshot) {
        let inner = self.lock();
        let rx = inner.tx.subscribe();
        (rx, Self::snapshot_locked(&inner, depth))
    }

    /// Book depth per side: (levels, total quantity) for bids, then asks.
    #[must_use]
    pub fn depth(&self) -> ((usize, i64), (usize, i64)) {
        let inner = self.lock();
        let side = |m: &BTreeMap<i64, i64>| (m.len(), m.values().sum());
        (side(&inner.book.bids), side(&inner.book.asks))
    }

    /// (feed seq, engine seq) of the last published message.
    #[must_use]
    pub fn seqs(&self) -> (u64, u64) {
        let inner = self.lock();
        (inner.seq, inner.engine_seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriber_sees_exactly_the_messages_after_its_snapshot() {
        let md = MarketData::new(16);
        let lvl = |price, qty| {
            (
                1,
                MdUpdate::Level {
                    side: Side::Sell,
                    price,
                    qty,
                },
            )
        };
        md.publish(&[lvl(101, 5), lvl(102, 7)]);
        let (mut rx, snap) = md.subscribe(usize::MAX);
        assert_eq!(snap.seq, 2);
        assert_eq!(snap.asks.len(), 2);
        md.publish(&[lvl(101, 0)]);
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.seq(), 3);
        assert!(rx.try_recv().is_err());
        let snap = md.snapshot(10);
        assert_eq!(snap.asks, vec![Level { price: 102, qty: 7 }]);
    }
}
