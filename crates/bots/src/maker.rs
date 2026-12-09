//! Market maker: keeps a ladder of quotes around the shared fair value,
//! skewed by its own inventory, and re-quotes (amend / new / cancel) when the
//! fair value moves or its quotes get filled.

use std::sync::Arc;
use std::time::Duration;

use engine::Side;
use gateway::protocol::{
    AmendReq, BinClientMsg, CancelReq, ErrorMsg, ExecReport, NewOrderReq, OrderType, Reason,
    ReportKind,
};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::account::Account;
use crate::bot::{Bucket, Strategy};
use crate::quoting::{ladder, reservation, Ladder, QuoteParams};
use crate::rng::Rng;

/// How often a maker re-evaluates its ladder.
pub const TICK: Duration = Duration::from_millis(50);
/// A request without an answer for this long is presumed lost.
const STALE: Duration = Duration::from_secs(3);
/// Pause after the gateway pushes back (`rate_limited`, `overloaded`, ...).
const PUSHBACK_PAUSE: Duration = Duration::from_millis(250);

/// Where one ladder slot's order is in its life cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    Empty,
    /// New order sent, waiting for the ack.
    Pending {
        client_order_id: u64,
        since: Instant,
    },
    Live {
        order_id: u64,
        price: i64,
        leaves: i64,
    },
    /// Amend sent; `price`/`leaves` are the values before it.
    Amending {
        order_id: u64,
        price: i64,
        leaves: i64,
        since: Instant,
    },
    Cancelling {
        order_id: u64,
        price: i64,
        leaves: i64,
        since: Instant,
    },
}

/// One position of the ladder (a side and a level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub side: Side,
    pub level: usize,
    pub state: SlotState,
    /// After a fill the slot is left empty this long (the visible refill).
    pub cooldown_until: Option<Instant>,
}

impl Slot {
    fn order_id(&self) -> Option<u64> {
        match self.state {
            SlotState::Live { order_id, .. }
            | SlotState::Amending { order_id, .. }
            | SlotState::Cancelling { order_id, .. } => Some(order_id),
            _ => None,
        }
    }
}

/// A request the maker wants to send for slot `slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    New {
        slot: usize,
        side: Side,
        price: i64,
        qty: i64,
    },
    Amend {
        slot: usize,
        order_id: u64,
        price: i64,
        qty: i64,
    },
    Cancel {
        slot: usize,
        order_id: u64,
    },
}

/// Diffs the current slots against the wanted ladder.
///
/// Slots are `levels` bids followed by `levels` asks. A slot waiting for an
/// answer is left alone; a cooling-down slot only gets cancelled if its side
/// should not quote at all. With `asks_first` (the ladder moved up) the ask
/// side is processed first so the bids never run into the old asks.
#[must_use]
pub fn plan(slots: &[Slot], target: &Ladder, now: Instant, asks_first: bool) -> Vec<Action> {
    let levels = slots.len() / 2;
    let mut order: Vec<usize> = (0..slots.len()).collect();
    if asks_first {
        order.rotate_left(levels);
    }
    let mut actions = Vec::new();
    for i in order {
        let slot = &slots[i];
        let wanted = match slot.side {
            Side::Buy => target.bids.get(slot.level),
            Side::Sell => target.asks.get(slot.level),
        };
        let cooling = slot.cooldown_until.is_some_and(|t| now < t);
        match (slot.state, wanted) {
            (SlotState::Live { order_id, .. }, None) => {
                actions.push(Action::Cancel { slot: i, order_id });
            }
            _ if cooling => {}
            (SlotState::Empty, Some(q)) => actions.push(Action::New {
                slot: i,
                side: q.side,
                price: q.price,
                qty: q.qty,
            }),
            (
                SlotState::Live {
                    order_id,
                    price,
                    leaves,
                },
                Some(q),
            ) if price != q.price || leaves * 2 < q.qty || leaves > q.qty * 2 => {
                // Small size drift (partial fills, jitter) is fine; reprice always.
                actions.push(Action::Amend {
                    slot: i,
                    order_id,
                    price: q.price,
                    qty: q.qty,
                });
            }
            _ => {}
        }
    }
    actions
}

/// Market-maker strategy.
#[derive(Debug)]
pub struct Maker {
    params: QuoteParams,
    refill_delay: Duration,
    slots: Vec<Slot>,
    bucket: Bucket,
    /// Messages per second this maker may send.
    rate: f64,
    next_client_id: u64,
    next_tick: Instant,
    paused_until: Option<Instant>,
    last_reservation: f64,
    fair: watch::Receiver<f64>,
    account: Arc<Account>,
    rng: Rng,
}

impl Maker {
    /// Draws this maker's ladder shape from `rng` around the shared settings.
    #[must_use]
    pub fn new(
        levels: usize,
        rate: f64,
        fair: watch::Receiver<f64>,
        account: Arc<Account>,
        mut rng: Rng,
    ) -> Self {
        let params = QuoteParams {
            half_spread: rng.uniform(1.0, 3.0),
            level_step: rng.range(1, 2),
            levels,
            base_qty: rng.range(10, 30),
            qty_step: rng.range(4, 10),
            skew_per_lot: rng.uniform(0.01, 0.03),
            max_inventory: rng.range(300, 600),
        };
        let refill_delay = Duration::from_millis(rng.range(300, 1500) as u64);
        Self::with_params(params, refill_delay, rate, fair, account, rng)
    }

    #[must_use]
    pub fn with_params(
        params: QuoteParams,
        refill_delay: Duration,
        rate: f64,
        fair: watch::Receiver<f64>,
        account: Arc<Account>,
        rng: Rng,
    ) -> Self {
        let now = Instant::now();
        // The burst must cover a full re-quote of both sides.
        let burst = (rate * 0.5).max(4.0 * params.levels as f64);
        let slots = [Side::Buy, Side::Sell]
            .iter()
            .flat_map(|&side| {
                (0..params.levels).map(move |level| Slot {
                    side,
                    level,
                    state: SlotState::Empty,
                    cooldown_until: None,
                })
            })
            .collect();
        tracing::info!(
            bot = %account.name,
            half_spread = params.half_spread,
            level_step = params.level_step,
            levels = params.levels,
            base_qty = params.base_qty,
            skew_per_lot = params.skew_per_lot,
            refill_ms = refill_delay.as_millis() as u64,
            rate,
            "maker configured"
        );
        Self {
            params,
            refill_delay,
            slots,
            bucket: Bucket::new(rate.max(1.0), burst, now),
            rate: rate.max(1.0),
            next_client_id: 1,
            next_tick: now,
            paused_until: None,
            // No previous ladder: the first comparison is false, bids go first.
            last_reservation: f64::NAN,
            fair,
            account,
            rng,
        }
    }

    #[must_use]
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    fn slot_by_order(&mut self, order_id: Option<u64>) -> Option<&mut Slot> {
        let id = order_id?;
        self.slots.iter_mut().find(|s| s.order_id() == Some(id))
    }

    fn slot_by_client(&mut self, client_order_id: u64) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| {
            matches!(s.state, SlotState::Pending { client_order_id: c, .. } if c == client_order_id)
        })
    }

    /// Requests that got no answer are presumed lost (e.g. an error reply
    /// that does not name the order); fall back to the last known state.
    fn expire_stale(&mut self, now: Instant) {
        for s in &mut self.slots {
            s.state = match s.state {
                SlotState::Pending { since, .. } if now - since > STALE => SlotState::Empty,
                SlotState::Amending {
                    order_id,
                    price,
                    leaves,
                    since,
                }
                | SlotState::Cancelling {
                    order_id,
                    price,
                    leaves,
                    since,
                } if now - since > STALE => SlotState::Live {
                    order_id,
                    price,
                    leaves,
                },
                other => other,
            };
        }
    }

    fn execute(&mut self, actions: &[Action], now: Instant, out: &mut Vec<BinClientMsg>) {
        for &action in actions {
            if !self.bucket.try_take(now) {
                break;
            }
            match action {
                Action::New {
                    slot,
                    side,
                    price,
                    qty,
                } => {
                    let client_order_id = self.next_client_id;
                    self.next_client_id += 1;
                    out.push(BinClientMsg::NewOrder(NewOrderReq {
                        client_order_id,
                        side,
                        order_type: OrderType::Limit,
                        price: Some(price),
                        qty,
                    }));
                    self.slots[slot].state = SlotState::Pending {
                        client_order_id,
                        since: now,
                    };
                }
                Action::Amend {
                    slot,
                    order_id,
                    price,
                    qty,
                } => {
                    out.push(BinClientMsg::Amend(AmendReq {
                        order_id,
                        price: Some(price),
                        qty,
                    }));
                    if let SlotState::Live { price, leaves, .. } = self.slots[slot].state {
                        self.slots[slot].state = SlotState::Amending {
                            order_id,
                            price,
                            leaves,
                            since: now,
                        };
                    }
                }
                Action::Cancel { slot, order_id } => {
                    out.push(BinClientMsg::Cancel(CancelReq { order_id }));
                    if let SlotState::Live { price, leaves, .. } = self.slots[slot].state {
                        self.slots[slot].state = SlotState::Cancelling {
                            order_id,
                            price,
                            leaves,
                            since: now,
                        };
                    }
                }
            }
        }
    }

    /// With budget to spare, resize resting quotes: real makers constantly
    /// adjust size, and it keeps the message rate near the target.
    fn jitter(&mut self, target: &Ladder, now: Instant, out: &mut Vec<BinClientMsg>) {
        // Spend about one tick's worth of budget, only while the bucket stays
        // well filled so a fair-value move can always be re-quoted at once.
        let per_tick = (self.rate * TICK.as_secs_f64()).ceil() as usize;
        for _ in 0..per_tick {
            if self.bucket.fill_ratio(now) < 0.6 {
                return;
            }
            let live: Vec<usize> = (0..self.slots.len())
                .filter(|&i| matches!(self.slots[i].state, SlotState::Live { .. }))
                .collect();
            if live.is_empty() {
                return;
            }
            let i = live[self.rng.range(0, live.len() as i64 - 1) as usize];
            let slot = self.slots[i];
            let wanted = match slot.side {
                Side::Buy => target.bids.get(slot.level),
                Side::Sell => target.asks.get(slot.level),
            };
            if let (SlotState::Live { order_id, .. }, Some(q)) = (slot.state, wanted) {
                let qty = ((q.qty as f64) * self.rng.uniform(0.6, 1.6))
                    .round()
                    .max(1.0) as i64;
                self.execute(
                    &[Action::Amend {
                        slot: i,
                        order_id,
                        price: q.price,
                        qty,
                    }],
                    now,
                    out,
                );
            }
        }
    }
}

impl Strategy for Maker {
    fn on_connect(&mut self, now: Instant) {
        for s in &mut self.slots {
            s.state = SlotState::Empty;
            s.cooldown_until = None;
        }
        self.paused_until = None;
        self.next_tick = now;
    }

    fn next_wake(&self) -> Instant {
        self.next_tick
    }

    fn on_timer(&mut self, now: Instant, out: &mut Vec<BinClientMsg>) {
        self.next_tick = now + TICK;
        if self.paused_until.is_some_and(|t| now < t) {
            return;
        }
        self.expire_stale(now);
        let fair = *self.fair.borrow();
        let inventory = self.account.lock().inventory;
        let target = ladder(&self.params, fair, inventory);
        let r = reservation(fair, inventory, self.params.skew_per_lot);
        let asks_first = r > self.last_reservation;
        self.last_reservation = r;
        let actions = plan(&self.slots, &target, now, asks_first);
        if actions.is_empty() {
            self.jitter(&target, now, out);
        } else {
            self.execute(&actions, now, out);
        }
    }

    fn on_report(&mut self, r: &ExecReport, now: Instant, out: &mut Vec<BinClientMsg>) {
        let refill = now + self.refill_delay;
        match r.kind {
            ReportKind::Ack => match self.slot_by_client(r.client_order_id) {
                Some(slot) => {
                    if let (Some(order_id), Some(price)) = (r.order_id, r.price) {
                        slot.state = SlotState::Live {
                            order_id,
                            price,
                            leaves: r.leaves_qty,
                        };
                    }
                }
                // A late ack for a request already given up on: no slot tracks
                // this order, so take it off the book at once (outside the
                // budget: it frees a slot of the per-owner order cap).
                None => {
                    if let Some(order_id) = r.order_id {
                        tracing::debug!(bot = %self.account.name, order_id, "cancelling late-acked order");
                        out.push(BinClientMsg::Cancel(CancelReq { order_id }));
                    }
                }
            },
            ReportKind::PartialFill | ReportKind::Fill => {
                if let Some(slot) = self.slot_by_order(r.order_id) {
                    slot.cooldown_until = Some(refill);
                    slot.state = match slot.state {
                        _ if r.leaves_qty == 0 => SlotState::Empty,
                        SlotState::Live {
                            order_id, price, ..
                        } => SlotState::Live {
                            order_id,
                            price,
                            leaves: r.leaves_qty,
                        },
                        SlotState::Amending {
                            order_id,
                            price,
                            since,
                            ..
                        } => SlotState::Amending {
                            order_id,
                            price,
                            leaves: r.leaves_qty,
                            since,
                        },
                        SlotState::Cancelling {
                            order_id,
                            price,
                            since,
                            ..
                        } => SlotState::Cancelling {
                            order_id,
                            price,
                            leaves: r.leaves_qty,
                            since,
                        },
                        other => other,
                    };
                }
            }
            ReportKind::Amended => {
                if let Some(slot) = self.slot_by_order(r.order_id) {
                    if let (Some(order_id), Some(price)) = (r.order_id, r.price) {
                        slot.state = SlotState::Live {
                            order_id,
                            price,
                            leaves: r.leaves_qty,
                        };
                    }
                }
            }
            ReportKind::Cancelled => {
                if let Some(slot) = self.slot_by_order(r.order_id) {
                    slot.state = SlotState::Empty;
                }
            }
            ReportKind::Rejected => {
                if matches!(
                    r.reason,
                    Some(
                        Reason::RateLimited
                            | Reason::Overloaded
                            | Reason::TooManyOrders
                            | Reason::ShuttingDown
                            // Pre-trade risk: the request is simply dropped;
                            // back off instead of re-sending it every tick.
                            | Reason::MaxOrderSize
                            | Reason::MaxNotional
                            | Reason::PriceBand
                            | Reason::PositionLimit
                    )
                ) {
                    self.paused_until = Some(now + PUSHBACK_PAUSE);
                }
                if let Some(slot) = self.slot_by_client(r.client_order_id) {
                    slot.state = SlotState::Empty;
                } else if let Some(slot) = self.slot_by_order(r.order_id) {
                    slot.state = match slot.state {
                        // The order is gone (filled or cancelled meanwhile).
                        _ if r.reason == Some(Reason::UnknownOrder) => SlotState::Empty,
                        SlotState::Amending {
                            order_id,
                            price,
                            leaves,
                            ..
                        }
                        | SlotState::Cancelling {
                            order_id,
                            price,
                            leaves,
                            ..
                        } => SlotState::Live {
                            order_id,
                            price,
                            leaves,
                        },
                        other => other,
                    };
                }
            }
        }
    }

    fn on_error(&mut self, _error: &ErrorMsg, now: Instant) {
        self.paused_until = Some(now + PUSHBACK_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::BotKind;
    use crate::quoting::Quote;

    fn params() -> QuoteParams {
        QuoteParams {
            half_spread: 2.0,
            level_step: 1,
            levels: 2,
            base_qty: 10,
            qty_step: 0,
            skew_per_lot: 0.1,
            max_inventory: 100,
        }
    }

    fn maker(fair: f64) -> (Maker, watch::Sender<f64>, Arc<Account>) {
        let (tx, rx) = watch::channel(fair);
        let account = Account::new("m".into(), BotKind::Maker);
        let m = Maker::with_params(
            params(),
            Duration::from_millis(500),
            1000.0,
            rx,
            account.clone(),
            Rng::new(1),
        );
        (m, tx, account)
    }

    fn report(kind: ReportKind, order_id: u64, cl: u64, price: i64, leaves: i64) -> ExecReport {
        ExecReport {
            kind,
            order_id: Some(order_id),
            client_order_id: cl,
            side: None,
            price: Some(price),
            last_qty: 0,
            leaves_qty: leaves,
            reason: None,
            engine_seq: 1,
        }
    }

    fn new_orders(out: &[BinClientMsg]) -> Vec<(u64, Side, i64)> {
        out.iter()
            .filter_map(|m| match m {
                BinClientMsg::NewOrder(n) => Some((n.client_order_id, n.side, n.price.unwrap())),
                _ => None,
            })
            .collect()
    }

    /// Places the initial ladder and acks every order (order id = 100 + client id).
    fn quoted(fair: f64) -> (Maker, watch::Sender<f64>, Arc<Account>, Instant) {
        let (mut m, tx, acc) = maker(fair);
        let now = Instant::now();
        m.on_connect(now);
        let mut out = Vec::new();
        m.on_timer(now, &mut out);
        for (cl, _, price) in new_orders(&out) {
            m.on_report(
                &report(ReportKind::Ack, 100 + cl, cl, price, 10),
                now,
                &mut out,
            );
        }
        (m, tx, acc, now)
    }

    #[test]
    fn first_tick_places_the_full_ladder() {
        let (mut m, _tx, _acc) = maker(100.0);
        let now = Instant::now();
        m.on_connect(now);
        let mut out = Vec::new();
        m.on_timer(now, &mut out);
        let prices: Vec<(Side, i64)> = new_orders(&out).iter().map(|o| (o.1, o.2)).collect();
        assert_eq!(
            prices,
            vec![
                (Side::Buy, 98),
                (Side::Buy, 97),
                (Side::Sell, 102),
                (Side::Sell, 103)
            ]
        );
        assert!(m
            .slots()
            .iter()
            .all(|s| matches!(s.state, SlotState::Pending { .. })));
    }

    #[test]
    fn steady_state_sends_nothing_but_fair_move_amends() {
        let (mut m, tx, _acc, now) = quoted(100.0);
        let target = ladder(&params(), 100.0, 0);
        assert!(plan(m.slots(), &target, now, false).is_empty());
        tx.send_replace(103.0);
        let actions = plan(m.slots(), &ladder(&params(), 103.0, 0), now, true);
        assert_eq!(actions.len(), 4);
        assert!(actions.iter().all(|a| matches!(a, Action::Amend { .. })));
        // Moving up: asks are amended before bids.
        assert!(matches!(actions[0], Action::Amend { price: 105, .. }));
        let mut out = Vec::new();
        m.on_timer(now + TICK, &mut out);
        assert_eq!(out.len(), 4);
        assert!(out.iter().all(|o| matches!(o, BinClientMsg::Amend(_))));
    }

    #[test]
    fn fill_skews_requote_after_refill_delay() {
        let (mut m, _tx, acc, now) = quoted(100.0);
        // Best bid (client 1 -> order 101) is fully filled: we are long 10.
        let mut fill = report(ReportKind::Fill, 101, 1, 98, 0);
        fill.side = Some(Side::Buy);
        fill.last_qty = 10;
        crate::bot::book_report(&acc, &fill);
        let mut out = Vec::new();
        m.on_report(&fill, now, &mut out);
        assert_eq!(acc.lock().inventory, 10);
        assert_eq!(m.slots()[0].state, SlotState::Empty);

        // Reservation drops by 1 tick: existing quotes are repriced, but the
        // filled slot waits for its refill delay.
        let t1 = now + TICK;
        m.on_timer(t1, &mut out);
        assert!(new_orders(&out).is_empty(), "no refill during cooldown");
        // Reservation 99: asks move from 102/103 to 101/102, the deeper bid from 97 to 96.
        let amended: Vec<Option<i64>> = out
            .iter()
            .filter_map(|o| match o {
                BinClientMsg::Amend(a) => Some(a.price),
                _ => None,
            })
            .collect();
        assert_eq!(amended, vec![Some(96), Some(101), Some(102)]);

        out.clear();
        m.on_timer(now + Duration::from_millis(600), &mut out);
        let refills = new_orders(&out);
        assert_eq!(refills.len(), 1);
        assert_eq!(refills[0].1, Side::Buy);
        assert_eq!(refills[0].2, 97, "skewed one tick down");
    }

    #[test]
    fn plan_cancels_quotes_the_ladder_no_longer_wants() {
        let now = Instant::now();
        let live = |side, level, order_id, price| Slot {
            side,
            level,
            state: SlotState::Live {
                order_id,
                price,
                leaves: 10,
            },
            cooldown_until: Some(now + Duration::from_secs(5)),
        };
        let slots = [live(Side::Buy, 0, 1, 98), live(Side::Sell, 0, 2, 102)];
        let target = Ladder {
            bids: vec![],
            asks: vec![Quote {
                side: Side::Sell,
                price: 102,
                qty: 10,
            }],
        };
        assert_eq!(
            plan(&slots, &target, now, false),
            vec![Action::Cancel {
                slot: 0,
                order_id: 1
            }]
        );
    }

    #[test]
    fn unanswered_requests_expire_and_pushback_pauses() {
        let (mut m, _tx, _acc) = maker(100.0);
        let now = Instant::now();
        m.on_connect(now);
        let mut out = Vec::new();
        m.on_timer(now, &mut out);
        out.clear();
        // Nothing comes back for longer than STALE: the ladder is re-sent.
        m.on_timer(now + STALE + TICK, &mut out);
        assert_eq!(new_orders(&out).len(), 4);

        let mut reject = report(ReportKind::Rejected, 0, 5, 0, 0);
        reject.order_id = None;
        reject.reason = Some(Reason::Overloaded);
        let t = now + STALE + TICK;
        m.on_report(&reject, t, &mut out);
        assert_eq!(m.slots()[0].state, SlotState::Empty, "client 5 is slot 0");
        out.clear();
        m.on_timer(t + TICK, &mut out);
        assert!(out.is_empty(), "paused after pushback");
    }
}
