//! Market-data client: a conflated JSON subscription kept in sync by the
//! snapshot/gap rules of the protocol, published as top-of-book levels.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use gateway::md::L2Book;
use gateway::protocol::{ClientMsg, Level, ServerMsg, SubscribeReq};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::account::Account;
use crate::conn::{Backoff, ConnError, Reconnect};
use crate::rng::Rng;

/// Levels per side kept in [`Top`].
pub const TOP_DEPTH: usize = 20;

/// The visible book near the touch, best first per side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Top {
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    /// `false` while disconnected or resynchronising: do not trade on it.
    pub live: bool,
}

impl Top {
    #[must_use]
    pub fn best_bid(&self) -> Option<i64> {
        self.bids.first().map(|l| l.price)
    }

    #[must_use]
    pub fn best_ask(&self) -> Option<i64> {
        self.asks.first().map(|l| l.price)
    }

    #[must_use]
    pub fn mid(&self) -> Option<f64> {
        Some((self.best_bid()? + self.best_ask()?) as f64 / 2.0)
    }
}

/// Applies the feed to a local book following the client rules of `PROTOCOL.md`.
#[derive(Debug, Default)]
pub struct BookSync {
    book: L2Book,
    last: Option<u64>,
}

/// What the caller has to do after a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The book changed.
    Updated,
    /// Nothing to do.
    Ignored,
    /// A gap: request a snapshot.
    Resync,
}

impl BookSync {
    /// Feeds one server message; returns the trades it carried in `trades`.
    pub fn apply(&mut self, msg: &ServerMsg, trades: &mut u64) -> SyncOutcome {
        match msg {
            ServerMsg::Snapshot(s) => {
                self.book.load(s);
                self.last = Some(s.seq);
                SyncOutcome::Updated
            }
            ServerMsg::Conflated(c) => {
                let Some(last) = self.last else {
                    return SyncOutcome::Ignored;
                };
                if c.seq <= last {
                    return SyncOutcome::Ignored;
                }
                if c.from_seq != last + 1 {
                    self.last = None;
                    return SyncOutcome::Resync;
                }
                for l in &c.levels {
                    self.book.set(l.side, l.price, l.qty);
                }
                *trades += c.trades.len() as u64 + c.trades_omitted;
                self.last = Some(c.seq);
                SyncOutcome::Updated
            }
            ServerMsg::Delta(d) => {
                let out = self.raw(d.seq);
                if out == SyncOutcome::Updated {
                    self.book.set(d.side, d.price, d.qty);
                }
                out
            }
            ServerMsg::Trade(t) => {
                let out = self.raw(t.seq);
                if out == SyncOutcome::Updated {
                    *trades += 1;
                }
                out
            }
            _ => SyncOutcome::Ignored,
        }
    }

    /// Raw-stream rule for one sequenced message.
    fn raw(&mut self, seq: u64) -> SyncOutcome {
        let Some(last) = self.last else {
            return SyncOutcome::Ignored;
        };
        if seq <= last {
            SyncOutcome::Ignored
        } else if seq == last + 1 {
            self.last = Some(seq);
            SyncOutcome::Updated
        } else {
            self.last = None;
            SyncOutcome::Resync
        }
    }

    #[must_use]
    pub fn top(&self) -> Top {
        let (bids, asks) = self.book.levels(TOP_DEPTH);
        Top {
            bids,
            asks,
            live: self.last.is_some(),
        }
    }
}

/// Keeps `tx` updated from a conflated subscription until `shutdown`.
pub async fn run(
    base_url: String,
    conflate_ms: u64,
    tx: watch::Sender<Top>,
    trades: Arc<AtomicU64>,
    account: Arc<Account>,
    shutdown: CancellationToken,
    mut rng: Rng,
) {
    let url = format!("{base_url}/ws");
    let mut reconnect = Reconnect::default();
    loop {
        let Some(mut conn) = reconnect
            .connect(&url, &account.name, &shutdown, &mut rng)
            .await
        else {
            break;
        };
        let subscribe = ClientMsg::Subscribe(SubscribeReq {
            conflate_ms: Some(conflate_ms),
        });
        let mut sync = BookSync::default();
        // A refused subscribe or snapshot (`rate_limited`, `subscription_limit`)
        // leaves the book dark; it is sent again after a backoff.
        let mut refused = Backoff::default();
        let mut retry_at: Option<Instant> = None;
        let end: Result<(), ConnError> = async {
            conn.send_json(&subscribe).await?;
            account.set_connected(true);
            loop {
                let retry = async {
                    match retry_at {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                };
                let msg = tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = retry => {
                        retry_at = None;
                        if !sync.top().live {
                            tracing::info!("retrying market-data subscribe");
                            conn.send_json(&subscribe).await?;
                        }
                        continue;
                    }
                    msg = conn.recv_json() => msg?,
                };
                let mut n = 0;
                match sync.apply(&msg, &mut n) {
                    SyncOutcome::Updated => {
                        if matches!(msg, ServerMsg::Snapshot(_)) {
                            refused.reset();
                            retry_at = None;
                        }
                        trades.fetch_add(n, Ordering::Relaxed);
                        tx.send_replace(sync.top());
                    }
                    SyncOutcome::Resync => {
                        tracing::info!("market-data gap, requesting snapshot");
                        tx.send_modify(|t| t.live = false);
                        conn.send_json(&ClientMsg::Snapshot).await?;
                    }
                    SyncOutcome::Ignored => {
                        if let ServerMsg::Error(e) = &msg {
                            account.lock().rejects += 1;
                            if !sync.top().live && retry_at.is_none() {
                                let delay = refused.next_delay(&mut rng);
                                tracing::warn!(code = ?e.code, message = %e.message, ?delay, "market-data request refused, retrying");
                                retry_at = Some(Instant::now() + delay);
                            } else {
                                tracing::warn!(code = ?e.code, message = %e.message, "market-data error");
                            }
                        }
                    }
                }
            }
        }
        .await;
        tx.send_modify(|t| t.live = false);
        match end {
            Ok(()) => {
                account.set_connected(false);
                conn.close().await;
                break;
            }
            Err(e) => {
                account.record_disconnect();
                tracing::warn!(bot = %account.name, error = %e, "market-data connection lost");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Side;
    use gateway::protocol::{BookSnapshot, ConflatedMsg, LevelUpdate};

    fn lvl(price: i64, qty: i64) -> Level {
        Level { price, qty }
    }

    #[test]
    fn conflated_stream_applies_in_order_and_detects_gaps() {
        let mut s = BookSync::default();
        let mut trades = 0;
        let snap = ServerMsg::Snapshot(BookSnapshot {
            seq: 10,
            engine_seq: 5,
            bids: vec![lvl(99, 5)],
            asks: vec![lvl(101, 4)],
        });
        assert_eq!(s.apply(&snap, &mut trades), SyncOutcome::Updated);
        let batch = |from_seq, seq, levels| {
            ServerMsg::Conflated(ConflatedMsg {
                from_seq,
                seq,
                engine_seq: 9,
                levels,
                trades: vec![],
                trades_omitted: 2,
            })
        };
        let up = vec![
            LevelUpdate {
                side: Side::Sell,
                price: 101,
                qty: 0,
            },
            LevelUpdate {
                side: Side::Sell,
                price: 102,
                qty: 7,
            },
        ];
        assert_eq!(
            s.apply(&batch(11, 14, up), &mut trades),
            SyncOutcome::Updated
        );
        assert_eq!(trades, 2);
        let top = s.top();
        assert!(top.live);
        assert_eq!(top.best_bid(), Some(99));
        assert_eq!(top.best_ask(), Some(102));
        assert_eq!(top.mid(), Some(100.5));
        // Stale batch ignored, gap triggers a resync.
        assert_eq!(
            s.apply(&batch(12, 14, vec![]), &mut trades),
            SyncOutcome::Ignored
        );
        assert_eq!(
            s.apply(&batch(16, 18, vec![]), &mut trades),
            SyncOutcome::Resync
        );
        assert!(!s.top().live);
        // Until the snapshot arrives, everything is ignored.
        assert_eq!(
            s.apply(&batch(19, 20, vec![]), &mut trades),
            SyncOutcome::Ignored
        );
    }
}
