//! Takers: Poisson arrivals of market and aggressive limit orders. And the
//! whale, which now and then sweeps several levels with one market order.

use std::sync::Arc;
use std::time::Duration;

use engine::Side;
use gateway::protocol::{
    BinClientMsg, CancelReq, ErrorMsg, ExecReport, NewOrderReq, OrderType, Reason, ReportKind,
};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::account::Account;
use crate::bot::{Bucket, Strategy};
use crate::md::Top;
use crate::rng::{Poisson, Rng};

/// A taker's resting leftover is cancelled after this long.
const LEFTOVER_TTL: Duration = Duration::from_millis(300);
/// An unanswered limit order stops steering the side choice after this long.
const PENDING_TTL: Duration = Duration::from_secs(2);
const SWEEP_INTERVAL: Duration = Duration::from_millis(100);
const PUSHBACK_PAUSE: Duration = Duration::from_millis(250);
/// Largest order a taker sends.
const MAX_TAKER_QTY: i64 = 60;

/// Probability of buying: 1/2, tilted against the taker's own inventory and
/// toward the fair value when the market has drifted from it.
#[must_use]
pub fn buy_probability(inventory: i64, mean_qty: f64, fair: f64, mid: Option<f64>) -> f64 {
    let inv_tilt = (inventory as f64 / (20.0 * mean_qty)).clamp(-0.25, 0.25);
    let fair_tilt = mid.map_or(0.0, |m| ((fair - m) * 0.05).clamp(-0.15, 0.15));
    (0.5 - inv_tilt + fair_tilt).clamp(0.1, 0.9)
}

/// Taker strategy.
#[derive(Debug)]
pub struct Taker {
    arrivals: Poisson,
    mean_qty: f64,
    market_share: f64,
    next_arrival: Instant,
    next_sweep: Instant,
    paused_until: Option<Instant>,
    /// Budget for new orders and cancels together: twice the arrival rate.
    bucket: Bucket,
    next_client_id: u64,
    /// Limit orders that may rest: (order id, acked at).
    open: Vec<(u64, Instant, Side)>,
    /// Limit orders sent but not acknowledged yet: (client order id, side,
    /// sent at). Forgotten after [`PENDING_TTL`] if no answer comes.
    pending: Vec<(u64, Side, Instant)>,
    md: watch::Receiver<Top>,
    fair: watch::Receiver<f64>,
    account: Arc<Account>,
    rng: Rng,
}

impl Taker {
    #[must_use]
    pub fn new(
        rate: f64,
        md: watch::Receiver<Top>,
        fair: watch::Receiver<f64>,
        account: Arc<Account>,
        mut rng: Rng,
    ) -> Self {
        let now = Instant::now();
        let mean_qty = rng.uniform(4.0, 10.0);
        let market_share = rng.uniform(0.4, 0.8);
        tracing::info!(bot = %account.name, rate, mean_qty, market_share, "taker configured");
        Self {
            arrivals: Poisson::new(rate.max(0.01)),
            bucket: Bucket::new(2.0 * rate.max(0.01) + 1.0, (rate * 0.5).max(10.0), now),
            mean_qty,
            market_share,
            next_arrival: now,
            next_sweep: now,
            paused_until: None,
            next_client_id: 1,
            open: Vec::new(),
            pending: Vec::new(),
            md,
            fair,
            account,
            rng,
        }
    }

    fn order(&mut self) -> Option<NewOrderReq> {
        let top = self.md.borrow().clone();
        if !top.live {
            return None;
        }
        let fair = *self.fair.borrow();
        let inventory = self.account.lock().inventory;
        // While a limit leftover of ours may rest, trade only on its side:
        // an opposite order would meet it and self-trade prevention would
        // cancel the new order.
        let resting = self
            .open
            .iter()
            .map(|o| o.2)
            .chain(self.pending.iter().map(|p| p.1))
            .next();
        let side = if let Some(side) = resting {
            side
        } else if self
            .rng
            .chance(buy_probability(inventory, self.mean_qty, fair, top.mid()))
        {
            Side::Buy
        } else {
            Side::Sell
        };
        let opposite = match side {
            Side::Buy => top.best_ask()?,
            Side::Sell => top.best_bid()?,
        };
        let qty = (1.0 + self.rng.exp(1.0 / self.mean_qty)).floor() as i64;
        let qty = qty.clamp(1, MAX_TAKER_QTY);
        let client_order_id = self.next_client_id;
        self.next_client_id += 1;
        let (order_type, price) = if self.rng.chance(self.market_share) {
            (OrderType::Market, None)
        } else {
            let through = self.rng.range(0, 2);
            let price = match side {
                Side::Buy => opposite + through,
                Side::Sell => (opposite - through).max(1),
            };
            (OrderType::Limit, Some(price))
        };
        Some(NewOrderReq {
            client_order_id,
            side,
            order_type,
            price,
            qty,
        })
    }
}

impl Strategy for Taker {
    fn on_connect(&mut self, now: Instant) {
        self.open.clear();
        self.pending.clear();
        self.paused_until = None;
        self.next_arrival = now + self.arrivals.next_gap(&mut self.rng);
        self.next_sweep = now + SWEEP_INTERVAL;
    }

    fn next_wake(&self) -> Instant {
        self.next_arrival.min(self.next_sweep)
    }

    fn on_timer(&mut self, now: Instant, out: &mut Vec<BinClientMsg>) {
        if now >= self.next_sweep {
            self.next_sweep = now + SWEEP_INTERVAL;
            self.pending.retain(|p| now - p.2 < PENDING_TTL);
            let bucket = &mut self.bucket;
            // Cancels share the message budget; one without a token waits
            // for the next sweep.
            self.open.retain(|&(order_id, at, _)| {
                if now - at >= LEFTOVER_TTL && bucket.try_take(now) {
                    out.push(BinClientMsg::Cancel(CancelReq { order_id }));
                    false
                } else {
                    true
                }
            });
        }
        if now >= self.next_arrival {
            // Schedule from the previous arrival to keep the rate, but never
            // build up a backlog after a pause.
            let gap = self.arrivals.next_gap(&mut self.rng);
            let floor = now.checked_sub(SWEEP_INTERVAL).unwrap_or(now);
            self.next_arrival = (self.next_arrival + gap).max(floor);
            if self.paused_until.is_some_and(|t| now < t) {
                return;
            }
            if !self.bucket.try_take(now) {
                return;
            }
            if let Some(order) = self.order() {
                if order.order_type == OrderType::Limit {
                    self.pending.push((order.client_order_id, order.side, now));
                }
                out.push(BinClientMsg::NewOrder(order));
            }
        }
    }

    fn on_report(&mut self, r: &ExecReport, now: Instant, _out: &mut Vec<BinClientMsg>) {
        match r.kind {
            // Market acks carry no price and never rest.
            ReportKind::Ack if r.price.is_some() => {
                self.pending.retain(|p| p.0 != r.client_order_id);
                if let (Some(id), Some(side)) = (r.order_id, r.side) {
                    self.open.push((id, now, side));
                }
            }
            ReportKind::Fill | ReportKind::Cancelled => {
                self.open.retain(|&(id, _, _)| Some(id) != r.order_id);
            }
            ReportKind::Rejected if r.order_id.is_none() => {
                // A new order refused before it got an id.
                self.pending.retain(|p| p.0 != r.client_order_id);
                self.paused_until = Some(now + PUSHBACK_PAUSE);
            }
            ReportKind::Rejected if r.reason != Some(Reason::UnknownOrder) => {
                self.paused_until = Some(now + PUSHBACK_PAUSE);
            }
            _ => {}
        }
    }

    fn on_error(&mut self, _error: &ErrorMsg, now: Instant) {
        self.paused_until = Some(now + PUSHBACK_PAUSE);
    }
}

/// The whale: waits, then sends one market order large enough to clear the
/// best few levels of one side, then waits again.
#[derive(Debug)]
pub struct Whale {
    mean_interval: Duration,
    next_sweep: Instant,
    next_client_id: u64,
    md: watch::Receiver<Top>,
    account: Arc<Account>,
    rng: Rng,
}

/// Shortest pause between two whale sweeps, whatever the configured interval.
pub const MIN_WHALE_GAP: Duration = Duration::from_secs(1);

/// Levels the whale always leaves standing on the side it hits.
pub const WHALE_SPARE_LEVELS: usize = 2;

/// Size of a sweep through `levels` best levels of `book_side`, leaving at
/// least [`WHALE_SPARE_LEVELS`] untouched. `None` if the side is too thin.
#[must_use]
pub fn sweep_qty(book_side: &[gateway::protocol::Level], levels: usize) -> Option<(i64, usize)> {
    let n = levels.min(book_side.len().saturating_sub(WHALE_SPARE_LEVELS));
    if n == 0 {
        return None;
    }
    Some((book_side[..n].iter().map(|l| l.qty).sum(), n))
}

impl Whale {
    #[must_use]
    pub fn new(
        mean_interval: Duration,
        md: watch::Receiver<Top>,
        account: Arc<Account>,
        rng: Rng,
    ) -> Self {
        Self {
            mean_interval,
            next_sweep: Instant::now(),
            next_client_id: 1,
            md,
            account,
            rng,
        }
    }

    fn schedule(&mut self, now: Instant) {
        // At least a third of the mean so sweeps never bunch up.
        let mean = self.mean_interval.as_secs_f64();
        let gap = (mean / 3.0 + self.rng.exp(1.5 / mean)).max(MIN_WHALE_GAP.as_secs_f64());
        self.next_sweep = now + Duration::try_from_secs_f64(gap).unwrap_or(MIN_WHALE_GAP);
    }
}

impl Strategy for Whale {
    fn on_connect(&mut self, now: Instant) {
        self.schedule(now);
    }

    fn next_wake(&self) -> Instant {
        self.next_sweep
    }

    fn on_timer(&mut self, now: Instant, out: &mut Vec<BinClientMsg>) {
        let top = self.md.borrow().clone();
        let inventory = self.account.lock().inventory;
        // Unwind the position half the time; otherwise pick a side at random.
        let side = if inventory != 0 && self.rng.chance(0.5) {
            if inventory > 0 {
                Side::Sell
            } else {
                Side::Buy
            }
        } else if self.rng.chance(0.5) {
            Side::Buy
        } else {
            Side::Sell
        };
        let book_side = match side {
            Side::Buy => &top.asks,
            Side::Sell => &top.bids,
        };
        let levels = self.rng.range(3, 5) as usize;
        match sweep_qty(book_side, levels).filter(|_| top.live) {
            Some((qty, swept)) => {
                let qty = qty.min(1_000_000);
                tracing::info!(bot = %self.account.name, ?side, qty, levels = swept, "whale sweep");
                out.push(BinClientMsg::NewOrder(NewOrderReq {
                    client_order_id: self.next_client_id,
                    side,
                    order_type: OrderType::Market,
                    price: None,
                    qty,
                }));
                self.next_client_id += 1;
                self.schedule(now);
            }
            // Book too thin right now (e.g. makers still refilling): retry soon.
            None => self.next_sweep = now + Duration::from_secs(1),
        }
    }

    fn on_report(&mut self, r: &ExecReport, _now: Instant, _out: &mut Vec<BinClientMsg>) {
        // A refused or self-trade-cancelled sweep is not retried: the next one
        // comes at its scheduled time.
        let refused = r.kind == ReportKind::Rejected
            || (r.kind == ReportKind::Cancelled && r.reason == Some(Reason::SelfTrade));
        if refused {
            tracing::info!(bot = %self.account.name, reason = ?r.reason, "whale sweep refused");
        }
    }

    fn on_error(&mut self, _error: &ErrorMsg, _now: Instant) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::BotKind;
    use gateway::protocol::Level;

    fn book() -> Top {
        let lv = |price, qty| Level { price, qty };
        Top {
            bids: vec![lv(99, 10), lv(98, 20), lv(97, 30), lv(96, 40)],
            asks: vec![lv(101, 5), lv(102, 15), lv(103, 25)],
            live: true,
        }
    }

    #[test]
    fn buy_probability_leans_against_inventory_and_toward_fair() {
        assert!((buy_probability(0, 5.0, 100.0, Some(100.0)) - 0.5).abs() < 1e-9);
        assert!(buy_probability(50, 5.0, 100.0, Some(100.0)) < 0.5);
        assert!(buy_probability(-50, 5.0, 100.0, Some(100.0)) > 0.5);
        assert!(
            buy_probability(0, 5.0, 100.0, Some(95.0)) > 0.5,
            "cheap market: buy"
        );
        let extreme = buy_probability(10_000, 5.0, 0.0, Some(1e6));
        assert!((0.1..=0.9).contains(&extreme));
    }

    #[test]
    fn sweep_leaves_spare_levels() {
        let b = book();
        assert_eq!(sweep_qty(&b.bids, 5), Some((30, 2)));
        assert_eq!(sweep_qty(&b.bids, 1), Some((10, 1)));
        assert_eq!(sweep_qty(&b.asks, 4), Some((5, 1)));
        assert_eq!(sweep_qty(&b.asks[..2], 4), None);
    }

    #[test]
    fn taker_arrivals_follow_rate_and_cross_the_spread() {
        let (_md_tx, md) = watch::channel(book());
        let (_f_tx, fair) = watch::channel(100.0);
        let acc = Account::new("t".into(), BotKind::Taker);
        let mut t = Taker::new(50.0, md, fair, acc, Rng::new(3));
        let start = Instant::now();
        t.on_connect(start);
        let mut out = Vec::new();
        // Simulate 20 s of timer wakeups; every order is acked and filled at
        // once, as a crossing order would be.
        let mut now = start;
        let mut answered = 0;
        let mut sink = Vec::new();
        while now < start + Duration::from_secs(20) {
            now = t.next_wake();
            t.on_timer(now, &mut out);
            for (i, m) in out.iter().enumerate().skip(answered) {
                if let BinClientMsg::NewOrder(o) = m {
                    let mut r = ExecReport {
                        kind: ReportKind::Ack,
                        order_id: Some(i as u64 + 1),
                        client_order_id: o.client_order_id,
                        side: Some(o.side),
                        price: o.price,
                        last_qty: 0,
                        leaves_qty: o.qty,
                        reason: None,
                        engine_seq: 1,
                    };
                    t.on_report(&r, now, &mut sink);
                    r.kind = ReportKind::Fill;
                    r.leaves_qty = 0;
                    t.on_report(&r, now, &mut sink);
                }
            }
            answered = out.len();
        }
        let orders: Vec<NewOrderReq> = out
            .iter()
            .filter_map(|m| match m {
                BinClientMsg::NewOrder(o) => Some(*o),
                _ => None,
            })
            .collect();
        assert!(
            (900..1100).contains(&orders.len()),
            "{} orders",
            orders.len()
        );
        for o in &orders {
            assert!((1..=MAX_TAKER_QTY).contains(&o.qty));
            match (o.order_type, o.side, o.price) {
                (OrderType::Market, _, None) => {}
                (OrderType::Limit, Side::Buy, Some(p)) => assert!(p >= 101),
                (OrderType::Limit, Side::Sell, Some(p)) => assert!(p <= 99),
                other => panic!("bad order {other:?}"),
            }
        }
        let buys = orders.iter().filter(|o| o.side == Side::Buy).count();
        assert!((350..650).contains(&buys), "{buys} buys");
    }

    #[test]
    fn taker_does_not_trade_against_its_own_resting_leftover() {
        let (_md_tx, md) = watch::channel(book());
        let (_f_tx, fair) = watch::channel(100.0);
        let acc = Account::new("t".into(), BotKind::Taker);
        let mut t = Taker::new(1000.0, md, fair, acc, Rng::new(9));
        let now = Instant::now();
        t.on_connect(now);
        // A buy leftover rests: every following order is a buy until it is gone.
        let ack = ExecReport {
            kind: ReportKind::Ack,
            order_id: Some(9),
            client_order_id: 99,
            side: Some(Side::Buy),
            price: Some(101),
            last_qty: 0,
            leaves_qty: 5,
            reason: None,
            engine_seq: 1,
        };
        let mut out = Vec::new();
        t.on_report(&ack, now, &mut out);
        let mut at = now;
        for _ in 0..50 {
            at = t.next_wake().min(now + Duration::from_millis(250));
            t.on_timer(at, &mut out);
        }
        assert!(at < now + LEFTOVER_TTL);
        let sides: Vec<Side> = out
            .iter()
            .filter_map(|m| match m {
                BinClientMsg::NewOrder(o) => Some(o.side),
                _ => None,
            })
            .collect();
        assert!(!sides.is_empty());
        assert!(sides.iter().all(|&s| s == Side::Buy), "{sides:?}");
    }

    #[test]
    fn taker_cancels_resting_leftovers() {
        let (_md_tx, md) = watch::channel(book());
        let (_f_tx, fair) = watch::channel(100.0);
        let acc = Account::new("t".into(), BotKind::Taker);
        let mut t = Taker::new(0.01, md, fair, acc, Rng::new(3));
        let now = Instant::now();
        t.on_connect(now);
        let ack = ExecReport {
            kind: ReportKind::Ack,
            order_id: Some(9),
            client_order_id: 1,
            side: Some(Side::Buy),
            price: Some(101),
            last_qty: 0,
            leaves_qty: 5,
            reason: None,
            engine_seq: 1,
        };
        let mut out = Vec::new();
        t.on_report(&ack, now, &mut out);
        t.on_timer(now + LEFTOVER_TTL + SWEEP_INTERVAL, &mut out);
        assert_eq!(out, vec![BinClientMsg::Cancel(CancelReq { order_id: 9 })]);
    }
}
