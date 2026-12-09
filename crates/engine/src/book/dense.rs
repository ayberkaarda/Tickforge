//! Optimised order book: dense tick-indexed levels, a slab of order nodes and
//! an FxHash id index.
//!
//! Layout (ADR 0003):
//!
//! - Per side, a dense array of [`Level`]s indexed by `price - base` covering a
//!   window of `window_ticks` prices, plus an occupancy bitmap (one bit per
//!   slot) so the next best level is found a word at a time.
//! - The best price per side is cached and only recomputed when the best level
//!   empties.
//! - Every resting order is a [`Node`] in one slab (`Vec<Node>` with an
//!   intrusive free list). A level is a doubly linked list threaded through the
//!   slab by index, so append, unlink and pop are O(1) and allocation free.
//! - `FxHashMap<OrderId, u32>` maps an id to its slab slot (pre-sized).
//! - Prices outside the window fall back to a `BTreeMap<Price, Level>` per side
//!   (the levels still live in the slab; only the level header moves). When a
//!   new level is created outside the window and the touch has left the middle
//!   half of the window, the window is re-centred on the touch: levels that
//!   leave the window move to the fallback map and fallback levels that enter
//!   it move into the array. Prices never change, so cached best prices stay
//!   valid across a re-centre.
//!
//! After warm-up (slab and index at their working size) the hot path does not
//! allocate as long as prices stay inside the window. The fallback map and the
//! re-centre are the only allocating paths.

use std::collections::BTreeMap;
use std::fmt;

use rustc_hash::FxHashMap;

use super::{reject, Depth, InvariantViolation, LevelView, Limits, OrderView, RestingOrder};
use crate::messages::{CancelReason, Command, Event, RejectReason};
use crate::types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};

/// Null link in the slab lists.
const NIL: u32 = u32::MAX;

/// Tuning knobs of [`DenseBook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DenseConfig {
    /// Prices covered by the dense array per side. Clamped to `64..=2^24`, then
    /// rounded up to a power of two.
    pub window_ticks: usize,
    /// Slab slots and id index entries reserved up front.
    pub order_capacity: usize,
}

impl Default for DenseConfig {
    fn default() -> Self {
        Self {
            window_ticks: 2048,
            order_capacity: 1 << 12,
        }
    }
}

/// One resting order, or a free slab slot (then `next` links the free list).
#[derive(Debug, Clone, Copy)]
struct Node {
    id: OrderId,
    qty: Qty,
    price: Price,
    prev: u32,
    next: u32,
    account: AccountId,
    side: Side,
    /// Applies when this order is amended into a crossing price.
    stp: StpMode,
}

/// The incoming side of a match: a new order, or an amended one re-entering.
#[derive(Debug, Clone, Copy)]
struct Taker {
    id: OrderId,
    side: Side,
    account: AccountId,
    stp: StpMode,
}

/// FIFO queue of resting orders at one price: a list through the slab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Level {
    head: u32,
    tail: u32,
    count: u32,
    total: Qty,
}

impl Level {
    const EMPTY: Level = Level {
        head: NIL,
        tail: NIL,
        count: 0,
        total: Qty::ZERO,
    };

    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn view(&self, price: Price) -> LevelView {
        LevelView {
            price,
            qty: self.total,
            orders: self.count as usize,
        }
    }
}

/// Order nodes with an intrusive free list.
#[derive(Debug)]
struct Slab {
    nodes: Vec<Node>,
    free: u32,
    free_len: usize,
}

impl Slab {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            free: NIL,
            free_len: 0,
        }
    }

    fn live(&self) -> usize {
        self.nodes.len() - self.free_len
    }

    fn get(&self, i: u32) -> &Node {
        &self.nodes[i as usize]
    }

    fn get_mut(&mut self, i: u32) -> &mut Node {
        &mut self.nodes[i as usize]
    }

    fn alloc(&mut self, node: Node) -> u32 {
        if self.free != NIL {
            let i = self.free;
            self.free = self.get(i).next;
            self.free_len -= 1;
            *self.get_mut(i) = node;
            i
        } else {
            let i = u32::try_from(self.nodes.len())
                .ok()
                .filter(|&i| i != NIL)
                .expect("order slab is limited to u32::MAX - 1 nodes");
            self.nodes.push(node);
            i
        }
    }

    fn release(&mut self, i: u32) {
        let free = self.free;
        let node = self.get_mut(i);
        node.next = free;
        node.prev = NIL;
        node.qty = Qty::ZERO;
        self.free = i;
        self.free_len += 1;
    }

    /// Appends node `i` to the tail of `level`.
    fn push_back(&mut self, level: &mut Level, i: u32) {
        let qty = self.get(i).qty;
        level.total = level
            .total
            .checked_add(qty)
            .expect("level headroom is checked before an order rests");
        let tail = level.tail;
        {
            let node = self.get_mut(i);
            node.prev = tail;
            node.next = NIL;
        }
        if tail == NIL {
            level.head = i;
        } else {
            self.get_mut(tail).next = i;
        }
        level.tail = i;
        level.count += 1;
    }

    /// Takes node `i` out of `level`, subtracting its quantity from the total.
    fn unlink(&mut self, level: &mut Level, i: u32) {
        let Node {
            prev, next, qty, ..
        } = *self.get(i);
        if prev == NIL {
            level.head = next;
        } else {
            self.get_mut(prev).next = next;
        }
        if next == NIL {
            level.tail = prev;
        } else {
            self.get_mut(next).prev = prev;
        }
        level.count -= 1;
        level.total -= qty;
    }
}

/// One side of the book: dense window, occupancy bitmap, fallback map, best price.
#[derive(Debug)]
struct Ladder {
    side: Side,
    levels: Box<[Level]>,
    bits: Box<[u64]>,
    far: BTreeMap<Price, Level>,
    best: Option<Price>,
}

impl Ladder {
    fn new(side: Side, window: usize) -> Self {
        Self {
            side,
            levels: vec![Level::EMPTY; window].into_boxed_slice(),
            bits: vec![0; window / 64].into_boxed_slice(),
            far: BTreeMap::new(),
            best: None,
        }
    }

    /// True when `a` is a strictly better price than `b` on this side.
    fn better(&self, a: Price, b: Price) -> bool {
        match self.side {
            Side::Buy => a > b,
            Side::Sell => a < b,
        }
    }

    fn slot(&self, base: i64, price: Price) -> Option<usize> {
        let offset = price.0.checked_sub(base)?;
        usize::try_from(offset)
            .ok()
            .filter(|&i| i < self.levels.len())
    }

    fn set_bit(&mut self, i: usize) {
        self.bits[i / 64] |= 1 << (i % 64);
    }

    fn clear_bit(&mut self, i: usize) {
        self.bits[i / 64] &= !(1 << (i % 64));
    }

    fn bit(&self, i: usize) -> bool {
        self.bits[i / 64] & (1 << (i % 64)) != 0
    }

    /// The non-empty level at `price`, if any.
    fn level(&self, base: i64, price: Price) -> Option<&Level> {
        match self.slot(base, price) {
            Some(i) => Some(&self.levels[i]).filter(|l| !l.is_empty()),
            None => self.far.get(&price),
        }
    }

    /// The non-empty level at `price`, if any.
    fn level_mut(&mut self, base: i64, price: Price) -> Option<&mut Level> {
        match self.slot(base, price) {
            Some(i) => Some(&mut self.levels[i]).filter(|l| !l.is_empty()),
            None => self.far.get_mut(&price),
        }
    }

    /// The level at `price`, created empty (and marked best if it is) when absent.
    fn level_or_insert(&mut self, base: i64, price: Price) -> &mut Level {
        if self.best.is_none_or(|best| self.better(price, best)) {
            self.best = Some(price);
        }
        match self.slot(base, price) {
            Some(i) => {
                self.set_bit(i);
                &mut self.levels[i]
            }
            None => self.far.entry(price).or_insert(Level::EMPTY),
        }
    }

    /// Forgets the (now empty) level at `price` and moves the best pointer on
    /// if it pointed there.
    fn drop_level(&mut self, base: i64, price: Price) {
        match self.slot(base, price) {
            Some(i) => {
                debug_assert!(self.levels[i].is_empty());
                self.levels[i] = Level::EMPTY;
                self.clear_bit(i);
            }
            None => {
                self.far.remove(&price);
            }
        }
        if self.best == Some(price) {
            self.best = self.next_best(base, price);
        }
    }

    /// Best remaining price given that nothing better than `from` exists.
    fn next_best(&self, base: i64, from: Price) -> Option<Price> {
        let len = self.levels.len() as i64;
        let offset = from.0.saturating_sub(base);
        let dense = match self.side {
            Side::Buy => (offset >= 0)
                .then(|| highest_set_at_or_below(&self.bits, offset.min(len - 1) as usize))
                .flatten(),
            Side::Sell => (offset < len)
                .then(|| lowest_set_at_or_above(&self.bits, offset.max(0) as usize))
                .flatten(),
        }
        .map(|i| Price(base + i as i64));
        let far = match self.side {
            Side::Buy => self.far.keys().next_back(),
            Side::Sell => self.far.keys().next(),
        }
        .copied();
        match (dense, far) {
            (Some(d), Some(f)) => Some(if self.better(f, d) { f } else { d }),
            (d, f) => d.or(f),
        }
    }

    /// Calls `f` for every non-empty level from best to worst until it
    /// returns `false`. Does not allocate.
    fn visit_best_first<F: FnMut(Price, &Level) -> bool>(&self, base: i64, mut f: F) {
        let end = Price(window_end(base, self.levels.len()));
        let below = self.far.range(..Price(base));
        let above = self.far.range(end..);
        let levels = &self.levels;
        let dense = |f: &mut F, w: usize, b: usize| {
            let i = w * 64 + b;
            f(Price(base + i as i64), &levels[i])
        };
        match self.side {
            Side::Sell => {
                for (p, l) in below {
                    if !f(*p, l) {
                        return;
                    }
                }
                for (w, &word) in self.bits.iter().enumerate() {
                    let mut word = word;
                    while word != 0 {
                        let b = word.trailing_zeros() as usize;
                        word &= word - 1;
                        if !dense(&mut f, w, b) {
                            return;
                        }
                    }
                }
                for (p, l) in above {
                    if !f(*p, l) {
                        return;
                    }
                }
            }
            Side::Buy => {
                for (p, l) in above.rev() {
                    if !f(*p, l) {
                        return;
                    }
                }
                for (w, &word) in self.bits.iter().enumerate().rev() {
                    let mut word = word;
                    while word != 0 {
                        let b = 63 - word.leading_zeros() as usize;
                        word &= !(1 << b);
                        if !dense(&mut f, w, b) {
                            return;
                        }
                    }
                }
                for (p, l) in below.rev() {
                    if !f(*p, l) {
                        return;
                    }
                }
            }
        }
    }

    /// Moves level headers between the dense array and the fallback map for a
    /// new window starting at `new_base`. Returns how many level headers moved.
    ///
    /// Costs O(moved levels x log fallback size): the fallback map is only
    /// touched for the levels that enter or leave the array, never rebuilt.
    fn rebase(&mut self, base: i64, new_base: i64) -> usize {
        let mut moved = 0;
        for w in 0..self.bits.len() {
            let mut word = self.bits[w];
            while word != 0 {
                let b = word.trailing_zeros() as usize;
                word &= word - 1;
                let i = w * 64 + b;
                self.far.insert(
                    Price(base + i as i64),
                    std::mem::replace(&mut self.levels[i], Level::EMPTY),
                );
                moved += 1;
            }
            self.bits[w] = 0;
        }
        let end = Price(window_end(new_base, self.levels.len()));
        while let Some(price) = self.far.range(Price(new_base)..end).next().map(|(p, _)| *p) {
            let level = self.far.remove(&price).expect("key was just found");
            let i = (price.0 - new_base) as usize;
            self.levels[i] = level;
            self.set_bit(i);
            moved += 1;
        }
        moved
    }
}

/// First price after a window of `len` slots starting at `base`. Bases are
/// clamped to `0..=i64::MAX - len`, so this cannot overflow.
fn window_end(base: i64, len: usize) -> i64 {
    base.saturating_add(len as i64)
}

/// Largest dense window accepted by [`DenseConfig`]: 2^24 ticks, already
/// 384 MiB of level headers per side.
const MAX_WINDOW: usize = 1 << 24;

fn highest_set_at_or_below(bits: &[u64], idx: usize) -> Option<usize> {
    let mut w = idx / 64;
    let mut word = bits[w] & (u64::MAX >> (63 - idx % 64));
    loop {
        if word != 0 {
            return Some(w * 64 + 63 - word.leading_zeros() as usize);
        }
        if w == 0 {
            return None;
        }
        w -= 1;
        word = bits[w];
    }
}

fn lowest_set_at_or_above(bits: &[u64], idx: usize) -> Option<usize> {
    let mut w = idx / 64;
    if w >= bits.len() {
        return None;
    }
    let mut word = bits[w] & (u64::MAX << (idx % 64));
    loop {
        if word != 0 {
            return Some(w * 64 + word.trailing_zeros() as usize);
        }
        w += 1;
        if w == bits.len() {
            return None;
        }
        word = bits[w];
    }
}

/// Optimised single-symbol order book with the same semantics as
/// [`BaselineBook`](super::BaselineBook).
pub struct DenseBook {
    bids: Ladder,
    asks: Ladder,
    /// Price of slot 0 of both dense arrays, kept in `0..=i64::MAX - len`: never
    /// negative, so `price - base` cannot overflow for the positive prices that
    /// reach the book, and `base + len` cannot overflow either.
    base: i64,
    slab: Slab,
    index: FxHashMap<OrderId, u32>,
    limits: Limits,
    recentres: u64,
    /// Commands processed so far, for the re-centre rate limit.
    commands: u64,
    /// No re-centre before this many commands have been processed.
    next_recentre_at: u64,
}

impl fmt::Debug for DenseBook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DenseBook")
            .field("base", &self.base)
            .field("window", &self.bids.levels.len())
            .field("best_bid", &self.bids.best)
            .field("best_ask", &self.asks.best)
            .field("orders", &self.index.len())
            .field("far_levels", &(self.bids.far.len() + self.asks.far.len()))
            .field("recentres", &self.recentres)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Default for DenseBook {
    fn default() -> Self {
        Self::new()
    }
}

impl DenseBook {
    /// Fewest commands between two re-centres.
    const RECENTRE_COOLDOWN_MIN: u64 = 64;

    /// An empty book with [`Limits::default`] and [`DenseConfig::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(Limits::default(), DenseConfig::default())
    }

    /// An empty book enforcing the given input limits.
    #[must_use]
    pub fn with_limits(limits: Limits) -> Self {
        Self::with_config(limits, DenseConfig::default())
    }

    /// An empty book with explicit limits and tuning.
    #[must_use]
    pub fn with_config(limits: Limits, config: DenseConfig) -> Self {
        let window = config
            .window_ticks
            .clamp(64, MAX_WINDOW)
            .next_power_of_two();
        Self {
            bids: Ladder::new(Side::Buy, window),
            asks: Ladder::new(Side::Sell, window),
            base: 0,
            slab: Slab::with_capacity(config.order_capacity),
            index: FxHashMap::with_capacity_and_hasher(config.order_capacity, Default::default()),
            limits,
            recentres: 0,
            commands: 0,
            next_recentre_at: 0,
        }
    }

    /// The input limits this book enforces.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Prices covered by the dense window, as `(first, len)`.
    #[must_use]
    pub fn window(&self) -> (Price, usize) {
        (Price(self.base), self.bids.levels.len())
    }

    /// How many times the window has been re-centred.
    #[must_use]
    pub fn recentres(&self) -> u64 {
        self.recentres
    }

    /// Levels currently held outside the dense window, both sides.
    #[must_use]
    pub fn far_levels(&self) -> usize {
        self.bids.far.len() + self.asks.far.len()
    }

    /// Apply one command and append the resulting events to `out`.
    ///
    /// Pure and deterministic. In debug builds every call ends with a check of
    /// the occupied levels, the index and the best prices (the full window scan
    /// of [`DenseBook::check_invariants`] is left to tests).
    pub fn process(&mut self, cmd: Command, out: &mut Vec<Event>) {
        self.commands += 1;
        match cmd {
            Command::NewOrder {
                id,
                side,
                kind,
                qty,
                account,
                stp,
            } => self.new_order(
                Taker {
                    id,
                    side,
                    account,
                    stp,
                },
                kind,
                qty,
                out,
            ),
            Command::Cancel { id } => self.cancel(id, out),
            Command::Amend {
                id,
                new_price,
                new_qty,
            } => self.amend(id, new_price, new_qty, out),
        }

        #[cfg(debug_assertions)]
        if let Err(err) = self.check(false) {
            panic!("order book invariant violated after {cmd:?}: {err}");
        }
    }

    // ---------------------------------------------------------------- read API

    /// Highest bid level, if any.
    #[must_use]
    pub fn best_bid(&self) -> Option<LevelView> {
        self.best_view(&self.bids)
    }

    /// Lowest ask level, if any.
    #[must_use]
    pub fn best_ask(&self) -> Option<LevelView> {
        self.best_view(&self.asks)
    }

    fn best_view(&self, ladder: &Ladder) -> Option<LevelView> {
        let price = ladder.best?;
        ladder.level(self.base, price).map(|l| l.view(price))
    }

    /// Up to `levels` price levels per side, best price first.
    #[must_use]
    pub fn depth(&self, levels: usize) -> Depth {
        let take = |ladder: &Ladder| {
            let mut views = Vec::with_capacity(levels.min(64));
            if levels > 0 {
                ladder.visit_best_first(self.base, |p, l| {
                    views.push(l.view(p));
                    views.len() < levels
                });
            }
            views
        };
        Depth {
            bids: take(&self.bids),
            asks: take(&self.asks),
        }
    }

    /// The live order with this id, if any.
    #[must_use]
    pub fn order(&self, id: OrderId) -> Option<OrderView> {
        let node = self.slab.get(*self.index.get(&id)?);
        Some(OrderView {
            id,
            side: node.side,
            price: node.price,
            qty: node.qty,
        })
    }

    /// Orders queued at one price level, in time priority (front first).
    #[must_use]
    pub fn queue(&self, side: Side, price: Price) -> Vec<OrderView> {
        let Some(level) = self.ladder(side).level(self.base, price) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(level.count as usize);
        let mut i = level.head;
        while i != NIL {
            let node = self.slab.get(i);
            out.push(OrderView {
                id: node.id,
                side,
                price,
                qty: node.qty,
            });
            i = node.next;
        }
        out
    }

    /// Every resting order in priority order: bids best price first, then
    /// asks best price first, each level front to back (see
    /// [`Book::resting_orders`](super::Book::resting_orders)).
    #[must_use]
    pub fn resting_orders(&self) -> Vec<RestingOrder> {
        let mut out = Vec::with_capacity(self.index.len());
        for ladder in [&self.bids, &self.asks] {
            ladder.visit_best_first(self.base, |price, level| {
                let mut i = level.head;
                while i != NIL {
                    let node = self.slab.get(i);
                    out.push(RestingOrder {
                        id: node.id,
                        side: node.side,
                        price,
                        qty: node.qty,
                        account: node.account,
                        stp: node.stp,
                    });
                    i = node.next;
                }
                true
            });
        }
        out
    }

    /// Number of live resting orders.
    #[must_use]
    pub fn order_count(&self) -> usize {
        self.index.len()
    }

    /// True when no order rests on either side.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Verify the structural invariants of the book.
    ///
    /// Everything [`BaselineBook::check_invariants`](super::BaselineBook::check_invariants)
    /// checks, plus the layout: occupancy bits match the dense slots (full
    /// window scan), fallback levels lie outside the window, the cached best
    /// prices are the true best, list links are consistent, nodes know their
    /// level, and the slab holds exactly the indexed orders.
    ///
    /// # Errors
    /// A description of the first broken invariant.
    pub fn check_invariants(&self) -> Result<(), InvariantViolation> {
        self.check(true)
    }

    fn check(&self, full_scan: bool) -> Result<(), InvariantViolation> {
        let fail = |msg: String| Err(InvariantViolation(msg));
        if self.base < 0 {
            return fail(format!("negative window base {}", self.base));
        }
        if let (Some(bid), Some(ask)) = (self.bids.best, self.asks.best) {
            if bid >= ask {
                return fail(format!(
                    "crossed book: best bid {} >= best ask {}",
                    bid.0, ask.0
                ));
            }
        }

        let mut resting = 0usize;
        for ladder in [&self.bids, &self.asks] {
            let side = ladder.side;
            if full_scan {
                for (i, level) in ladder.levels.iter().enumerate() {
                    if ladder.bit(i) == level.is_empty() {
                        return fail(format!(
                            "{side:?} slot {i} occupancy bit disagrees with its level"
                        ));
                    }
                    if level.is_empty() && *level != Level::EMPTY {
                        return fail(format!("{side:?} slot {i} empty level is not reset"));
                    }
                }
            }
            for price in ladder.far.keys() {
                if ladder.slot(self.base, *price).is_some() {
                    return fail(format!(
                        "{side:?} fallback level {} lies inside the window",
                        price.0
                    ));
                }
            }

            let mut true_best = None;
            let mut result = Ok(());
            ladder.visit_best_first(self.base, |price, level| {
                if true_best.is_none() {
                    true_best = Some(price);
                }
                match self.check_level(side, price, level) {
                    Ok(n) => {
                        resting += n;
                        true
                    }
                    Err(err) => {
                        result = Err(err);
                        false
                    }
                }
            });
            result?;
            if true_best != ladder.best {
                return fail(format!(
                    "{side:?} cached best {:?} != actual best {:?}",
                    ladder.best.map(|p| p.0),
                    true_best.map(|p| p.0)
                ));
            }
        }

        if resting != self.index.len() {
            return fail(format!(
                "index holds {} ids but levels hold {resting} orders",
                self.index.len()
            ));
        }
        if self.slab.live() != resting {
            return fail(format!(
                "slab holds {} live nodes but levels hold {resting} orders",
                self.slab.live()
            ));
        }
        Ok(())
    }

    /// Checks one level's list and returns its order count.
    fn check_level(
        &self,
        side: Side,
        price: Price,
        level: &Level,
    ) -> Result<usize, InvariantViolation> {
        let fail = |msg: String| Err(InvariantViolation(msg));
        if price.0 <= 0 {
            return fail(format!("{side:?} level at non-positive price {}", price.0));
        }
        if level.is_empty() {
            return fail(format!("empty {side:?} level at {}", price.0));
        }
        let mut sum = Qty::ZERO;
        let mut n = 0usize;
        let mut prev = NIL;
        let mut i = level.head;
        while i != NIL {
            if n > self.slab.nodes.len() {
                return fail(format!("{side:?} level {} list has a cycle", price.0));
            }
            let node = self.slab.get(i);
            if node.prev != prev {
                return fail(format!("{side:?} level {} broken prev link", price.0));
            }
            if node.side != side || node.price != price {
                return fail(format!(
                    "order {} sits at {side:?} {} but records {:?} {}",
                    node.id.0, price.0, node.side, node.price.0
                ));
            }
            if !node.qty.is_positive() {
                return fail(format!(
                    "order {} has non-positive qty {}",
                    node.id.0, node.qty.0
                ));
            }
            if self.index.get(&node.id) != Some(&i) {
                return fail(format!(
                    "order {} at {side:?} {} is missing or misplaced in the index",
                    node.id.0, price.0
                ));
            }
            sum = sum.checked_add(node.qty).ok_or_else(|| {
                InvariantViolation(format!(
                    "{side:?} level {} sum of orders overflows",
                    price.0
                ))
            })?;
            n += 1;
            prev = i;
            i = node.next;
        }
        if level.tail != prev {
            return fail(format!(
                "{side:?} level {} tail is not the last node",
                price.0
            ));
        }
        if n != level.count as usize {
            return fail(format!(
                "{side:?} level {} count {} != {n} linked orders",
                price.0, level.count
            ));
        }
        if sum != level.total {
            return fail(format!(
                "{side:?} level {} total {} != sum of orders {}",
                price.0, level.total.0, sum.0
            ));
        }
        Ok(n)
    }

    // ---------------------------------------------------------------- commands

    fn new_order(&mut self, taker: Taker, kind: OrderKind, qty: Qty, out: &mut Vec<Event>) {
        let Taker { id, side, .. } = taker;
        if self.index.contains_key(&id) {
            return reject(id, RejectReason::DuplicateId, out);
        }
        let limit = match kind {
            OrderKind::Limit { price } => Some(price),
            OrderKind::Market => None,
        };
        let checked = self.limits.check(qty, limit).and_then(|()| match limit {
            Some(price) => self.check_headroom(side, price, Qty::ZERO, qty),
            None => Ok(()),
        });
        if let Err(reason) = checked {
            return reject(id, reason, out);
        }

        out.push(Event::Accepted {
            id,
            side,
            kind,
            qty,
        });
        let (remaining, stopped) = self.match_incoming(taker, limit, qty, out);
        if stopped {
            out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::SelfTrade,
            });
        } else if remaining.is_positive() {
            match limit {
                Some(price) => self.rest(taker, price, remaining, out),
                None => out.push(Event::Cancelled {
                    id,
                    remaining,
                    reason: CancelReason::NoLiquidity,
                }),
            }
        }
    }

    fn cancel(&mut self, id: OrderId, out: &mut Vec<Event>) {
        match self.remove_resting(id, out) {
            Some(remaining) => out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::UserRequested,
            }),
            None => reject(id, RejectReason::UnknownId, out),
        }
    }

    fn amend(&mut self, id: OrderId, new_price: Option<Price>, new_qty: Qty, out: &mut Vec<Event>) {
        let Some(&slot) = self.index.get(&id) else {
            return reject(id, RejectReason::UnknownId, out);
        };
        let Node {
            side,
            price: old_price,
            qty: current,
            account,
            stp,
            ..
        } = *self.slab.get(slot);
        let price = new_price.unwrap_or(old_price);
        let checked = self.limits.check(new_qty, new_price).and_then(|()| {
            let leaving = if price == old_price {
                current
            } else {
                Qty::ZERO
            };
            self.check_headroom(side, price, leaving, new_qty)
        });
        if let Err(reason) = checked {
            return reject(id, reason, out);
        }

        if price == old_price {
            let base = self.base;
            let ladder = match side {
                Side::Buy => &mut self.bids,
                Side::Sell => &mut self.asks,
            };
            let level = ladder
                .level_mut(base, price)
                .expect("indexed order has a level");
            let priority_kept = new_qty <= current;
            if priority_kept {
                self.slab.get_mut(slot).qty = new_qty;
                level.total -= current - new_qty;
            } else {
                self.slab.unlink(level, slot);
                self.slab.get_mut(slot).qty = new_qty;
                self.slab.push_back(level, slot);
            }
            let total = level.total;
            out.push(Event::Amended {
                id,
                side,
                price,
                qty: new_qty,
                priority_kept,
            });
            if new_qty != current {
                out.push(Event::BookDelta {
                    side,
                    price,
                    qty: total,
                });
            }
            return;
        }

        out.push(Event::Amended {
            id,
            side,
            price,
            qty: new_qty,
            priority_kept: false,
        });
        self.remove_resting(id, out);
        let taker = Taker {
            id,
            side,
            account,
            stp,
        };
        let (remaining, stopped) = self.match_incoming(taker, Some(price), new_qty, out);
        if stopped {
            out.push(Event::Cancelled {
                id,
                remaining,
                reason: CancelReason::SelfTrade,
            });
        } else if remaining.is_positive() {
            self.rest(taker, price, remaining, out);
        }
    }

    // ---------------------------------------------------------------- internals

    fn ladder(&self, side: Side) -> &Ladder {
        match side {
            Side::Buy => &self.bids,
            Side::Sell => &self.asks,
        }
    }

    fn check_headroom(
        &self,
        side: Side,
        price: Price,
        leaving: Qty,
        adding: Qty,
    ) -> Result<(), RejectReason> {
        let total = self
            .ladder(side)
            .level(self.base, price)
            .map_or(Qty::ZERO, |l| l.total);
        (total - leaving)
            .checked_add(adding)
            .map(|_| ())
            .ok_or(RejectReason::QtyTooLarge)
    }

    /// Match an incoming order against the opposite side until it is filled or
    /// the best opposite price no longer satisfies `limit` (`None` = market).
    /// Returns the unfilled quantity, and `true` when self-trade prevention
    /// stopped the order (its remainder must then be cancelled, not rested).
    fn match_incoming(
        &mut self,
        taker: Taker,
        limit: Option<Price>,
        qty: Qty,
        out: &mut Vec<Event>,
    ) -> (Qty, bool) {
        // Two copies of the loop: with prevention off, the self-trade check
        // and the per-level change tracking compile away entirely.
        if taker.stp == StpMode::None {
            self.match_loop::<false>(taker, limit, qty, out)
        } else {
            self.match_loop::<true>(taker, limit, qty, out)
        }
    }

    fn match_loop<const STP: bool>(
        &mut self,
        taker: Taker,
        limit: Option<Price>,
        mut qty: Qty,
        out: &mut Vec<Event>,
    ) -> (Qty, bool) {
        let Taker {
            id: taker_id,
            side,
            account,
            stp,
        } = taker;
        let maker_side = side.opposite();
        let base = self.base;
        let (ladder, slab, index) = match maker_side {
            Side::Buy => (&mut self.bids, &mut self.slab, &mut self.index),
            Side::Sell => (&mut self.asks, &mut self.slab, &mut self.index),
        };

        while qty.is_positive() {
            let Some(price) = ladder.best else { break };
            let crosses = match (limit, side) {
                (None, _) => true,
                (Some(limit), Side::Buy) => price <= limit,
                (Some(limit), Side::Sell) => price >= limit,
            };
            if !crosses {
                break;
            }

            let level = ladder
                .level_mut(base, price)
                .expect("the best price has a level");
            let mut changed = false;
            let mut stopped = false;
            while qty.is_positive() && level.head != NIL {
                let head = level.head;
                let maker = slab.get_mut(head);
                if STP && maker.account == account {
                    if stp != StpMode::CancelNewest {
                        let (maker_id, remaining) = (maker.id, maker.qty);
                        slab.unlink(level, head);
                        slab.release(head);
                        index.remove(&maker_id);
                        out.push(Event::Cancelled {
                            id: maker_id,
                            remaining,
                            reason: CancelReason::SelfTrade,
                        });
                        changed = true;
                    }
                    if stp != StpMode::CancelOldest {
                        stopped = true;
                        break;
                    }
                    continue;
                }
                changed = true;
                let fill = qty.min(maker.qty);
                maker.qty -= fill;
                level.total -= fill;
                qty -= fill;
                out.push(Event::Trade {
                    maker_id: maker.id,
                    taker_id,
                    price,
                    qty: fill,
                    aggressor: side,
                });
                if !maker.qty.is_positive() {
                    let maker_id = maker.id;
                    slab.unlink(level, head);
                    slab.release(head);
                    index.remove(&maker_id);
                }
            }

            let total = level.total;
            let emptied = level.is_empty();
            // A level left untouched (stopped at its first order) gets no delta.
            if !STP || changed {
                out.push(Event::BookDelta {
                    side: maker_side,
                    price,
                    qty: total,
                });
            }
            if emptied {
                ladder.drop_level(base, price);
            }
            if STP && stopped {
                return (qty, true);
            }
        }
        (qty, false)
    }

    /// Append an order to the tail of its level and publish the new level total.
    fn rest(&mut self, taker: Taker, price: Price, qty: Qty, out: &mut Vec<Event>) {
        let Taker {
            id,
            side,
            account,
            stp,
        } = taker;
        if self.ladder(side).slot(self.base, price).is_none()
            && !self.ladder(side).far.contains_key(&price)
        {
            self.maybe_recentre(price);
        }
        let slot = self.slab.alloc(Node {
            id,
            qty,
            price,
            prev: NIL,
            next: NIL,
            account,
            side,
            stp,
        });
        let base = self.base;
        let ladder = match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };
        let level = ladder.level_or_insert(base, price);
        self.slab.push_back(level, slot);
        let total = level.total;
        self.index.insert(id, slot);
        out.push(Event::BookDelta {
            side,
            price,
            qty: total,
        });
    }

    /// Remove a resting order, publishing its level's new total. Returns the
    /// order's open quantity, or `None` when the id is not live.
    fn remove_resting(&mut self, id: OrderId, out: &mut Vec<Event>) -> Option<Qty> {
        let slot = self.index.remove(&id)?;
        let Node {
            side, price, qty, ..
        } = *self.slab.get(slot);
        let base = self.base;
        let ladder = match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };
        let level = ladder
            .level_mut(base, price)
            .expect("indexed order has a level");
        self.slab.unlink(level, slot);
        let total = level.total;
        let emptied = level.is_empty();
        self.slab.release(slot);
        if emptied {
            ladder.drop_level(base, price);
        }
        out.push(Event::BookDelta {
            side,
            price,
            qty: total,
        });
        Some(qty)
    }

    /// Called before a new level is created outside the window. Re-centres the
    /// window on the touch when the touch has left the middle half of the
    /// window (or the book is empty); otherwise the level goes to the fallback
    /// map, as a far-from-the-market order should.
    ///
    /// Re-centres are rate limited: after one that moved `m` level headers, the
    /// next is allowed only `max(64, 8 m)` commands later. A stream that makes
    /// the touch jump back and forth (far stub quotes plus cancels of the only
    /// near level) therefore pays at most a few nanoseconds per command for
    /// re-centring, amortised; in between, new out-of-window levels use the
    /// fallback map, which costs what the baseline book pays.
    fn maybe_recentre(&mut self, incoming: Price) {
        if self.commands < self.next_recentre_at {
            return;
        }
        let touch = match (self.bids.best, self.asks.best) {
            (Some(b), Some(a)) => b.0 + (a.0 - b.0) / 2,
            (Some(b), None) => b.0,
            (None, Some(a)) => a.0,
            (None, None) => incoming.0,
        };
        let len = self.bids.levels.len() as i64;
        let middle = (self.base + len / 4)..(self.base + 3 * len / 4);
        if middle.contains(&touch) {
            return;
        }
        let new_base = touch.saturating_sub(len / 2).clamp(0, i64::MAX - len);
        if new_base == self.base {
            return;
        }
        let moved = self.bids.rebase(self.base, new_base) + self.asks.rebase(self.base, new_base);
        self.base = new_base;
        self.recentres += 1;
        self.next_recentre_at = self
            .commands
            .saturating_add((8 * moved as u64).max(Self::RECENTRE_COOLDOWN_MIN));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(id: u64, side: Side, price: i64, qty: i64) -> Command {
        Command::NewOrder {
            id: OrderId(id),
            side,
            kind: OrderKind::Limit {
                price: Price(price),
            },
            qty: Qty(qty),
            account: AccountId(0),
            stp: StpMode::None,
        }
    }

    fn small() -> DenseBook {
        DenseBook::with_config(
            Limits::default(),
            DenseConfig {
                window_ticks: 64,
                order_capacity: 4,
            },
        )
    }

    #[test]
    fn node_stays_forty_bytes() {
        assert_eq!(std::mem::size_of::<Node>(), 40);
    }

    #[test]
    fn bitmap_scans_find_neighbours() {
        let bits = [0b1000_0001u64, 0, 1 << 63];
        assert_eq!(highest_set_at_or_below(&bits, 191), Some(191));
        assert_eq!(highest_set_at_or_below(&bits, 190), Some(7));
        assert_eq!(highest_set_at_or_below(&bits, 6), Some(0));
        assert_eq!(lowest_set_at_or_above(&bits, 1), Some(7));
        assert_eq!(lowest_set_at_or_above(&bits, 8), Some(191));
        assert_eq!(lowest_set_at_or_above(&bits, 192), None);
        assert_eq!(highest_set_at_or_below(&[0, 0], 127), None);
    }

    #[test]
    fn first_order_centres_the_window() {
        let mut book = small();
        let mut out = Vec::new();
        book.process(limit(1, Side::Buy, 10_000, 5), &mut out);
        assert_eq!(book.window(), (Price(10_000 - 32), 64));
        assert_eq!(book.far_levels(), 0);
        assert_eq!(book.check_invariants(), Ok(()));
    }

    #[test]
    fn far_orders_use_the_fallback_and_drift_recentres() {
        let mut book = small();
        let mut reference = super::super::BaselineBook::new();
        let mut cmds = vec![
            limit(1, Side::Buy, 1_000, 5),
            limit(2, Side::Sell, 1_002, 5),
            // Far from the touch: fallback map, no re-centre.
            limit(3, Side::Buy, 10, 5),
            limit(4, Side::Sell, 5_000, 5),
        ];
        // Then the market walks up and out of the window, and back down.
        let mut id = 10;
        for px in (1_003..1_400)
            .step_by(3)
            .chain((600..1_400).rev().step_by(5))
        {
            cmds.push(limit(id, Side::Buy, px, 2));
            cmds.push(limit(id + 1, Side::Sell, px + 2, 3));
            id += 2;
        }
        cmds.push(Command::NewOrder {
            id: OrderId(id),
            side: Side::Buy,
            kind: OrderKind::Market,
            qty: Qty(1_000_000),
            account: AccountId(0),
            stp: StpMode::None,
        });
        for (n, cmd) in cmds.into_iter().enumerate() {
            let (mut got, mut want) = (Vec::new(), Vec::new());
            book.process(cmd, &mut got);
            reference.process(cmd, &mut want);
            assert_eq!(got, want, "command {n}: {cmd:?}");
            assert_eq!(book.check_invariants(), Ok(()));
            assert_eq!(book.depth(usize::MAX), reference.depth(usize::MAX));
            if n == 3 {
                assert_eq!(book.recentres(), 1);
                assert_eq!(book.far_levels(), 2);
            }
        }
        assert!(book.recentres() > 2, "{book:?}");
    }

    #[test]
    fn slab_reuses_released_nodes() {
        let mut book = small();
        let mut out = Vec::new();
        for i in 0..100 {
            book.process(limit(i, Side::Buy, 100, 1), &mut out);
            book.process(Command::Cancel { id: OrderId(i) }, &mut out);
        }
        assert_eq!(book.slab.nodes.len(), 1);
        assert!(book.is_empty());
        assert_eq!(book.check_invariants(), Ok(()));
    }

    #[test]
    fn invariant_checker_detects_stale_bit() {
        let mut book = small();
        let mut out = Vec::new();
        book.process(limit(1, Side::Buy, 100, 1), &mut out);
        book.bids.set_bit(0);
        assert!(book.check_invariants().is_err());
    }

    #[test]
    fn invariant_checker_detects_wrong_best() {
        let mut book = small();
        let mut out = Vec::new();
        book.process(limit(1, Side::Buy, 100, 1), &mut out);
        book.process(limit(2, Side::Buy, 101, 1), &mut out);
        book.bids.best = Some(Price(100));
        assert!(book.check_invariants().is_err());
    }
}
