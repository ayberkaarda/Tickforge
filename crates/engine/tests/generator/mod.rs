//! Command-stream generator shared by the property tests (`property.rs`) and
//! the coverage statistics (`property_stats.rs`).
//!
//! Streams are generated as [`Op`]s rather than raw commands: ids refer to
//! "the i-th live order", "a queued (non-tail) order" or "a retired id", prices
//! to an offset from a moving mid or from the opposite touch. That keeps
//! streams meaningful while they shrink, so a failure reduces to a few readable
//! steps. [`Resolver`] turns ops into concrete commands from the reference
//! book's current state.

#![allow(dead_code)]

use std::fmt;

use engine::{AccountId, Command, Limits, OrderId, OrderKind, Price, Qty, Side, StpMode};
use proptest::prelude::*;
use proptest::strategy::{NewTree, ValueTree};
use proptest::test_runner::TestRunner;

use crate::reference::ReferenceBook;

// ---------------------------------------------------------------------- model

/// Input limits for one scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitsKind {
    /// Small bounds: price and qty limits are reachable by ordinary streams.
    Tight,
    /// `Limits::default()`.
    Default,
    /// Everything up to `i64::MAX` is allowed, so level totals can overflow.
    Permissive,
}

impl LimitsKind {
    pub fn limits(self) -> Limits {
        match self {
            LimitsKind::Tight => Limits {
                max_qty: Qty(1_000),
                max_price: Price(4_000),
            },
            LimitsKind::Default => Limits::default(),
            LimitsKind::Permissive => Limits {
                max_qty: Qty(i64::MAX),
                max_price: Price(i64::MAX),
            },
        }
    }
}

/// Where the mid price starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// A comfortable distance from both bounds.
    Middle,
    /// `1 + n`: prices run into zero.
    Floor(u8),
    /// `max_price - n`: prices run into the upper limit.
    Ceiling(u8),
}

/// A price relative to the generator's state.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PriceSpec {
    /// `mid + offset`.
    Near(i16),
    /// `n` ticks through the opposite touch (or the mid when that side is empty).
    Cross(u8),
    /// A boundary value.
    Edge(Edge),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Zero,
    MinusOne,
    One,
    Two,
    MaxMinusOne,
    Max,
    MaxPlusOne,
    I64Max,
    I64Min,
}

/// A quantity relative to the limits or the book.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QtySpec {
    Lots(u16),
    Zero,
    Negative,
    /// `limits.max_qty`.
    Max,
    /// `limits.max_qty + 1`.
    OverMax,
    /// `i64::MAX / 2 + 1`: two of these overflow a level total.
    Half,
    /// Everything resting on the opposite side plus `n`.
    Sweep(u16),
}

/// Which order id a command uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IdSpec {
    /// Never used before.
    Fresh,
    /// The i-th live order in arrival order (modulo the count; fresh if none).
    Live(u8),
    /// The i-th live order that is not last in its level's queue, so that
    /// amending or cancelling it changes who trades first (falls back to
    /// `Live` when every level holds one order).
    Queued(u8),
    /// The i-th id that once rested on the book and is no longer live (fresh if
    /// none).
    Retired(u8),
    /// A fixed id outside the fresh range.
    Raw(u8),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AmendPrice {
    /// `new_price: None`.
    Keep,
    /// `new_price` equal to the current price.
    Same,
    /// Current price plus an offset.
    Shift(i16),
    /// Through the opposite touch.
    Cross(u8),
    To(PriceSpec),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AmendQty {
    Same,
    /// Current open quantity minus `n` (may reach zero or below).
    Down(u16),
    Up(u16),
    To(QtySpec),
}

/// Account and self-trade mode of a new order. Accounts come from a set of
/// [`ACCOUNTS`], so an aggressor often meets its own resting orders.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Who {
    pub account: u8,
    pub stp: StpMode,
}

impl Who {
    pub fn account(self) -> AccountId {
        AccountId(u32::from(self.account))
    }
}

/// Number of distinct accounts in generated streams.
pub const ACCOUNTS: u8 = 3;

/// One generated step. Most map to one command; `Storm` to several, `Drift` to none.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Limit {
        side: Side,
        price: PriceSpec,
        qty: QtySpec,
        id: IdSpec,
        who: Who,
    },
    Market {
        side: Side,
        qty: QtySpec,
        id: IdSpec,
        who: Who,
    },
    Cancel(IdSpec),
    Amend {
        id: IdSpec,
        price: AmendPrice,
        qty: AmendQty,
    },
    /// Cancel up to `n` live orders (one side, or both), earliest first.
    Storm {
        side: Option<Side>,
        n: u8,
    },
    /// Move the mid.
    Drift(i16),
    /// Rest `n` passive orders, alternating sides, a few ticks either side of
    /// the mid (only ever the first op), so queues start several orders deep.
    Seed(u8),
}

#[derive(Clone)]
pub struct Scenario {
    pub limits: LimitsKind,
    pub start: Start,
    pub ops: Vec<Op>,
}

// ------------------------------------------------------------- Debug output

pub fn side_name(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

impl fmt::Debug for PriceSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            PriceSpec::Near(0) => write!(f, "mid"),
            PriceSpec::Near(o) => write!(f, "mid{o:+}"),
            PriceSpec::Cross(n) => write!(f, "cross+{n}"),
            PriceSpec::Edge(e) => write!(f, "{e:?}"),
        }
    }
}

impl fmt::Debug for QtySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            QtySpec::Lots(n) => write!(f, "{n}"),
            QtySpec::Zero => write!(f, "0"),
            QtySpec::Negative => write!(f, "-1"),
            QtySpec::Max => write!(f, "max_qty"),
            QtySpec::OverMax => write!(f, "max_qty+1"),
            QtySpec::Half => write!(f, "i64::MAX/2+1"),
            QtySpec::Sweep(n) => write!(f, "book+{n}"),
        }
    }
}

impl fmt::Debug for IdSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            IdSpec::Fresh => write!(f, "fresh"),
            IdSpec::Live(i) => write!(f, "live[{i}]"),
            IdSpec::Queued(i) => write!(f, "queued[{i}]"),
            IdSpec::Retired(i) => write!(f, "retired[{i}]"),
            IdSpec::Raw(i) => write!(f, "raw#{}", RAW_ID_BASE + u64::from(i)),
        }
    }
}

impl fmt::Debug for AmendPrice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            AmendPrice::Keep => write!(f, "keep"),
            AmendPrice::Same => write!(f, "same"),
            AmendPrice::Shift(o) => write!(f, "px{o:+}"),
            AmendPrice::Cross(n) => write!(f, "cross+{n}"),
            AmendPrice::To(p) => write!(f, "{p:?}"),
        }
    }
}

impl fmt::Debug for AmendQty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            AmendQty::Same => write!(f, "same"),
            AmendQty::Down(n) => write!(f, "qty-{n}"),
            AmendQty::Up(n) => write!(f, "qty+{n}"),
            AmendQty::To(q) => write!(f, "{q:?}"),
        }
    }
}

impl fmt::Debug for Who {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "acct={} stp={}", self.account, stp_name(self.stp))
    }
}

pub fn stp_name(stp: StpMode) -> &'static str {
    match stp {
        StpMode::None => "none",
        StpMode::CancelNewest => "newest",
        StpMode::CancelOldest => "oldest",
        StpMode::CancelBoth => "both",
    }
}

impl fmt::Debug for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Op::Limit {
                side,
                price,
                qty,
                id,
                who,
            } => write!(
                f,
                "{} {qty:?} @ {price:?} id={id:?} {who:?}",
                side_name(side)
            ),
            Op::Market { side, qty, id, who } => {
                write!(f, "{} {qty:?} @ market id={id:?} {who:?}", side_name(side))
            }
            Op::Cancel(id) => write!(f, "cancel {id:?}"),
            Op::Amend { id, price, qty } => write!(f, "amend {id:?} price={price:?} qty={qty:?}"),
            Op::Storm { side: Some(s), n } => write!(f, "cancel storm: {n} {}s", side_name(s)),
            Op::Storm { side: None, n } => write!(f, "cancel storm: {n} orders"),
            Op::Drift(d) => write!(f, "mid {d:+}"),
            Op::Seed(n) => write!(f, "seed {n} resting orders"),
        }
    }
}

impl fmt::Debug for Scenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Scenario {{ limits: {:?}, start: {:?} }}",
            self.limits, self.start
        )?;
        for (i, op) in self.ops.iter().enumerate() {
            writeln!(f, "  {i:>3}: {op:?}")?;
        }
        Ok(())
    }
}

// --------------------------------------------------------------- strategies

pub fn side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Buy), Just(Side::Sell)]
}

pub fn edge() -> impl Strategy<Value = Edge> {
    prop_oneof![
        Just(Edge::One),
        Just(Edge::Two),
        Just(Edge::Max),
        Just(Edge::MaxMinusOne),
        Just(Edge::Zero),
        Just(Edge::MinusOne),
        Just(Edge::MaxPlusOne),
        Just(Edge::I64Max),
        Just(Edge::I64Min),
    ]
}

/// Mostly clustered around the mid, sometimes through the touch, a far jump or
/// a boundary value.
pub fn price() -> impl Strategy<Value = PriceSpec> {
    prop_oneof![
        8 => (-12i16..=12).prop_map(PriceSpec::Near),
        3 => (0u8..4).prop_map(PriceSpec::Cross),
        1 => (-400i16..=400).prop_map(PriceSpec::Near),
        1 => edge().prop_map(PriceSpec::Edge),
    ]
}

/// Mostly small lots, sometimes large or invalid.
pub fn qty() -> impl Strategy<Value = QtySpec> {
    prop_oneof![
        12 => (1u16..=10).prop_map(QtySpec::Lots),
        3 => (11u16..=200).prop_map(QtySpec::Lots),
        1 => Just(QtySpec::Zero),
        1 => Just(QtySpec::Negative),
        1 => Just(QtySpec::Max),
        1 => Just(QtySpec::OverMax),
        1 => Just(QtySpec::Half),
    ]
}

/// Like [`qty`], plus sizes that exceed everything on the opposite side.
pub fn market_qty() -> impl Strategy<Value = QtySpec> {
    prop_oneof![
        4 => qty(),
        2 => (0u16..5).prop_map(QtySpec::Sweep),
    ]
}

/// Ids for new orders: mostly fresh, sometimes clashing with a live order.
pub fn new_id() -> impl Strategy<Value = IdSpec> {
    prop_oneof![
        12 => Just(IdSpec::Fresh),
        2 => any::<u8>().prop_map(IdSpec::Retired),
        1 => any::<u8>().prop_map(IdSpec::Live),
        1 => (0u8..4).prop_map(IdSpec::Raw),
    ]
}

/// Ids for cancels and amends: mostly live, sometimes stale or unknown.
pub fn target_id() -> impl Strategy<Value = IdSpec> {
    prop_oneof![
        8 => any::<u8>().prop_map(IdSpec::Queued),
        6 => any::<u8>().prop_map(IdSpec::Live),
        2 => any::<u8>().prop_map(IdSpec::Retired),
        1 => (0u8..4).prop_map(IdSpec::Raw),
        1 => Just(IdSpec::Fresh),
    ]
}

/// Ids for amends: biased towards orders with others queued behind them, where
/// keeping or losing priority is observable.
pub fn amend_id() -> impl Strategy<Value = IdSpec> {
    prop_oneof![
        12 => any::<u8>().prop_map(IdSpec::Queued),
        4 => any::<u8>().prop_map(IdSpec::Live),
        2 => any::<u8>().prop_map(IdSpec::Retired),
        1 => (0u8..4).prop_map(IdSpec::Raw),
        1 => Just(IdSpec::Fresh),
    ]
}

pub fn amend_price() -> impl Strategy<Value = AmendPrice> {
    prop_oneof![
        6 => Just(AmendPrice::Keep),
        2 => Just(AmendPrice::Same),
        4 => (-6i16..=6).prop_map(AmendPrice::Shift),
        2 => (0u8..4).prop_map(AmendPrice::Cross),
        1 => price().prop_map(AmendPrice::To),
    ]
}

pub fn amend_qty() -> impl Strategy<Value = AmendQty> {
    prop_oneof![
        2 => Just(AmendQty::Same),
        4 => (1u16..4).prop_map(AmendQty::Down),
        1 => (4u16..12).prop_map(AmendQty::Down),
        4 => (1u16..20).prop_map(AmendQty::Up),
        1 => qty().prop_map(AmendQty::To),
    ]
}

/// Every self-trade mode; `None` a little more often than each of the others.
pub fn stp() -> impl Strategy<Value = StpMode> {
    prop_oneof![
        3 => Just(StpMode::None),
        2 => Just(StpMode::CancelNewest),
        2 => Just(StpMode::CancelOldest),
        2 => Just(StpMode::CancelBoth),
    ]
}

pub fn who() -> impl Strategy<Value = Who> {
    (0..ACCOUNTS, stp()).prop_map(|(account, stp)| Who { account, stp })
}

pub fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        10 => (side(), price(), qty(), new_id(), who())
            .prop_map(|(side, price, qty, id, who)| Op::Limit { side, price, qty, id, who }),
        3 => (side(), market_qty(), new_id(), who())
            .prop_map(|(side, qty, id, who)| Op::Market { side, qty, id, who }),
        4 => target_id().prop_map(Op::Cancel),
        8 => (amend_id(), amend_price(), amend_qty())
            .prop_map(|(id, price, qty)| Op::Amend { id, price, qty }),
        1 => (prop::option::of(side()), 1u8..12).prop_map(|(side, n)| Op::Storm { side, n }),
        2 => prop_oneof![4 => -8i16..=8, 1 => -400i16..=400].prop_map(Op::Drift),
    ]
}

pub fn scenario() -> impl Strategy<Value = Scenario> {
    let limits = prop_oneof![
        3 => Just(LimitsKind::Tight),
        1 => Just(LimitsKind::Default),
        1 => Just(LimitsKind::Permissive),
    ];
    let start = prop_oneof![
        3 => Just(Start::Middle),
        1 => (0u8..40).prop_map(Start::Floor),
        1 => (0u8..40).prop_map(Start::Ceiling),
    ];
    // Half the scenarios start from a pre-seeded book of 20-50 resting orders,
    // so deep queues and priority-relevant amends are common.
    let seed = prop::option::of(20u8..=50);
    (limits, start, seed, Ops(op())).prop_map(|(limits, start, seed, mut ops)| {
        if let Some(n) = seed {
            ops.insert(0, Op::Seed(n));
        }
        Scenario { limits, start, ops }
    })
}

pub const MAX_OPS: usize = 160;

/// A list of up to [`MAX_OPS`] ops with a more thorough shrinker than
/// `prop::collection::vec`, which deletes elements in a single pass: once an
/// op shrinks so that the failure happens earlier, ops that were needed before
/// become removable, so this one repeats the deletion pass after every round
/// that made progress, and only then shrinks individual ops.
#[derive(Debug)]
struct Ops<S>(S);

impl<S: Strategy> Strategy for Ops<S> {
    type Tree = OpsTree<S::Tree>;
    type Value = Vec<S::Value>;

    fn new_tree(&self, runner: &mut TestRunner) -> NewTree<Self> {
        let len = (1..MAX_OPS).new_tree(runner)?.current();
        let elems = (0..len)
            .map(|_| self.0.new_tree(runner))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(OpsTree {
            included: vec![true; elems.len()],
            elems,
            phase: Phase::Delete(0),
            progress: false,
            last: None,
        })
    }
}

#[derive(Clone, Copy)]
enum Phase {
    /// Try deleting elements from this index on.
    Delete(usize),
    /// Try shrinking elements from this index on.
    Shrink(usize),
}

#[derive(Clone, Copy)]
enum Step {
    Deleted(usize),
    Shrunk(usize),
}

struct OpsTree<T> {
    elems: Vec<T>,
    included: Vec<bool>,
    phase: Phase,
    /// Whether a simplification stuck during the current round.
    progress: bool,
    /// The last simplification, until it is accepted or undone.
    last: Option<Step>,
}

impl<T: ValueTree> ValueTree for OpsTree<T> {
    type Value = Vec<T::Value>;

    fn current(&self) -> Self::Value {
        self.elems
            .iter()
            .zip(&self.included)
            .filter(|(_, &keep)| keep)
            .map(|(e, _)| e.current())
            .collect()
    }

    fn simplify(&mut self) -> bool {
        // Being asked to simplify again means the last step still failed: keep it.
        if self.last.take().is_some() {
            self.progress = true;
        }
        loop {
            match self.phase {
                Phase::Delete(from) => {
                    let live = self.included.iter().filter(|&&k| k).count();
                    let next = (from..self.elems.len()).find(|&i| self.included[i]);
                    match next {
                        Some(i) if live > 1 => {
                            self.included[i] = false;
                            self.phase = Phase::Delete(i + 1);
                            self.last = Some(Step::Deleted(i));
                            return true;
                        }
                        _ => self.phase = Phase::Shrink(0),
                    }
                }
                Phase::Shrink(i) if i >= self.elems.len() => {
                    if !std::mem::take(&mut self.progress) {
                        return false;
                    }
                    self.phase = Phase::Delete(0);
                }
                Phase::Shrink(i) => {
                    if self.included[i] && self.elems[i].simplify() {
                        self.last = Some(Step::Shrunk(i));
                        return true;
                    }
                    self.phase = Phase::Shrink(i + 1);
                }
            }
        }
    }

    fn complicate(&mut self) -> bool {
        match self.last {
            Some(Step::Deleted(i)) => {
                self.included[i] = true;
                self.last = None;
                true
            }
            Some(Step::Shrunk(i)) => {
                let more = self.elems[i].complicate();
                if !more {
                    self.last = None;
                }
                more
            }
            None => false,
        }
    }
}

// ------------------------------------------------------------ op resolution

const SEED_MODES: [StpMode; 4] = [
    StpMode::None,
    StpMode::CancelNewest,
    StpMode::CancelOldest,
    StpMode::CancelBoth,
];

/// Ids from `Raw` start here; fresh ids count up from 1 and never reach it.
pub const RAW_ID_BASE: u64 = 1_000_000;

/// Turns ops into concrete commands, using the reference book's state.
pub struct Resolver {
    pub limits: Limits,
    mid: i64,
    next_id: u64,
    /// Every id seen resting on the book, in first-seen order.
    rested: Vec<u64>,
}

impl Resolver {
    pub fn new(s: &Scenario) -> Self {
        let limits = s.limits.limits();
        let max = limits.max_price.0;
        let mid = match s.start {
            Start::Middle => match s.limits {
                LimitsKind::Tight => max / 2,
                LimitsKind::Default => 1_000_000_000,
                LimitsKind::Permissive => 1_000_000,
            },
            Start::Floor(n) => 1 + i64::from(n),
            Start::Ceiling(n) => max - i64::from(n),
        };
        Self {
            limits,
            mid,
            next_id: 1,
            rested: Vec::new(),
        }
    }

    fn id(&mut self, spec: IdSpec, book: &ReferenceBook) -> OrderId {
        let live = book.orders();
        let queued: Vec<u64> = live
            .iter()
            .filter(|o| book.queue(o.side, o.price).last().map(|t| t.id) != Some(o.id))
            .map(|o| o.id.0)
            .collect();
        let id = match spec {
            IdSpec::Queued(i) if !queued.is_empty() => queued[usize::from(i) % queued.len()],
            IdSpec::Live(i) | IdSpec::Queued(i) if !live.is_empty() => {
                live[usize::from(i) % live.len()].id.0
            }
            IdSpec::Retired(i) => {
                let retired: Vec<u64> = self
                    .rested
                    .iter()
                    .copied()
                    .filter(|&u| live.iter().all(|o| o.id.0 != u))
                    .collect();
                if retired.is_empty() {
                    self.fresh()
                } else {
                    retired[usize::from(i) % retired.len()]
                }
            }
            IdSpec::Raw(i) => RAW_ID_BASE + u64::from(i),
            IdSpec::Fresh | IdSpec::Live(_) | IdSpec::Queued(_) => self.fresh(),
        };
        OrderId(id)
    }

    fn fresh(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn price(&self, spec: PriceSpec, side: Side, book: &ReferenceBook) -> Price {
        let max = self.limits.max_price.0;
        Price(match spec {
            PriceSpec::Near(o) => self.mid.saturating_add(i64::from(o)),
            PriceSpec::Cross(n) => match (side, book.best_price(side.opposite())) {
                (Side::Buy, Some(ask)) => ask.0.saturating_add(i64::from(n)),
                (Side::Sell, Some(bid)) => bid.0.saturating_sub(i64::from(n)),
                (_, None) => self.mid,
            },
            PriceSpec::Edge(e) => match e {
                Edge::Zero => 0,
                Edge::MinusOne => -1,
                Edge::One => 1,
                Edge::Two => 2,
                Edge::MaxMinusOne => max - 1,
                Edge::Max => max,
                Edge::MaxPlusOne => max.saturating_add(1),
                Edge::I64Max => i64::MAX,
                Edge::I64Min => i64::MIN,
            },
        })
    }

    fn qty(&self, spec: QtySpec, side: Side, book: &ReferenceBook) -> Qty {
        let max = self.limits.max_qty.0;
        Qty(match spec {
            QtySpec::Lots(n) => i64::from(n),
            QtySpec::Zero => 0,
            QtySpec::Negative => -1,
            QtySpec::Max => max,
            QtySpec::OverMax => max.saturating_add(1),
            QtySpec::Half => i64::MAX / 2 + 1,
            QtySpec::Sweep(n) => {
                let resting = book.side_total(side.opposite()) + i128::from(n);
                i64::try_from(resting).unwrap_or(i64::MAX).max(1)
            }
        })
    }

    /// Remember which ids rest on the book now, for `Retired`. Ops map to at
    /// most one order-adding command, so looking once per op sees every order
    /// that rested (except after the last op, where it no longer matters).
    fn observe(&mut self, book: &ReferenceBook) {
        for o in book.orders() {
            if !self.rested.contains(&o.id.0) {
                self.rested.push(o.id.0);
            }
        }
    }

    pub fn resolve(&mut self, op: Op, book: &ReferenceBook) -> Vec<Command> {
        self.observe(book);
        match op {
            Op::Limit {
                side,
                price,
                qty,
                id,
                who,
            } => vec![Command::NewOrder {
                id: self.id(id, book),
                side,
                kind: OrderKind::Limit {
                    price: self.price(price, side, book),
                },
                qty: self.qty(qty, side, book),
                account: who.account(),
                stp: who.stp,
            }],
            Op::Market { side, qty, id, who } => vec![Command::NewOrder {
                id: self.id(id, book),
                side,
                kind: OrderKind::Market,
                qty: self.qty(qty, side, book),
                account: who.account(),
                stp: who.stp,
            }],
            Op::Cancel(id) => vec![Command::Cancel {
                id: self.id(id, book),
            }],
            Op::Amend { id, price, qty } => {
                let id = self.id(id, book);
                // A target that is not live gets a placeholder; the books reject it.
                let (side, cur_price, cur_qty) = book
                    .order(id)
                    .map_or((Side::Buy, Price(self.mid), Qty(1)), |o| {
                        (o.side, o.price, o.qty)
                    });
                let new_price = match price {
                    AmendPrice::Keep => None,
                    AmendPrice::Same => Some(cur_price),
                    AmendPrice::Shift(o) => Some(Price(cur_price.0.saturating_add(i64::from(o)))),
                    AmendPrice::Cross(n) => Some(self.price(PriceSpec::Cross(n), side, book)),
                    AmendPrice::To(p) => Some(self.price(p, side, book)),
                };
                let new_qty = match qty {
                    AmendQty::Same => cur_qty,
                    AmendQty::Down(n) => Qty(cur_qty.0 - i64::from(n)),
                    AmendQty::Up(n) => Qty(cur_qty.0.saturating_add(i64::from(n))),
                    AmendQty::To(q) => self.qty(q, side, book),
                };
                vec![Command::Amend {
                    id,
                    new_price,
                    new_qty,
                }]
            }
            Op::Storm { side, n } => book
                .orders()
                .iter()
                .filter(|o| side.is_none_or(|s| s == o.side))
                .take(usize::from(n))
                .map(|o| Command::Cancel { id: o.id })
                .collect(),
            Op::Seed(n) => (0..i64::from(n))
                .map(|i| {
                    let (side, sign) = if i % 2 == 0 {
                        (Side::Buy, -1)
                    } else {
                        (Side::Sell, 1)
                    };
                    let ticks = 1 + (i / 2) % 4;
                    Command::NewOrder {
                        id: OrderId(self.fresh()),
                        side,
                        kind: OrderKind::Limit {
                            price: Price(self.mid.saturating_add(sign * ticks)),
                        },
                        qty: Qty(1 + (i * 7) % 9),
                        // Seeded orders spread over the accounts and modes too:
                        // the mode matters if one is later amended across.
                        account: AccountId((i % i64::from(ACCOUNTS)) as u32),
                        stp: SEED_MODES[((i / 3) % 4) as usize],
                    }
                })
                .collect(),
            Op::Drift(d) => {
                self.mid = self.mid.saturating_add(i64::from(d)).max(1);
                Vec::new()
            }
        }
    }
}
