//! Generator coverage statistics for the property tests.
//!
//! Uses the same generator as `property.rs` (`generator/mod.rs`) and asserts
//! that priority-relevant amends are a reasonable share of the stream.
//!
//! Run with `cargo test -p engine --release --test property_stats -- --nocapture`
//! to print how often the streams reach the interesting regions of the book.

mod generator;
mod reference;

use std::collections::BTreeMap;

use engine::{
    CancelReason, Command, DenseBook, DenseConfig, Event, OrderId, OrderKind, Price, Qty,
};
use generator::{scenario, Resolver, Scenario};
use proptest::strategy::{Strategy, ValueTree};
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use reference::ReferenceBook;

#[derive(Default)]
struct Stats {
    scenarios: u64,
    commands: u64,
    limits_accepted: u64,
    limits_crossing: u64,
    limits_multi_level: u64,
    markets_accepted: u64,
    markets_no_liquidity: u64,
    markets_exact_exhaust: u64,
    markets_empty_book: u64,
    amend_keep_down: u64,
    amend_keep_down_single: u64,
    amend_keep_same: u64,
    amend_same_up: u64,
    amend_move_passive: u64,
    amend_move_crossing: u64,
    amend_move_full_fill: u64,
    cancels_ok: u64,
    id_reuse_accepted: u64,
    rejects: BTreeMap<String, u64>,
    double_invalid_new: u64,
    max_levels_side: usize,
    max_orders: usize,
    depth_ge_10: u64,
    recentres_total: u64,
    scenarios_with_recentre: u64,
    ops_len: Vec<usize>,
    max_queue: usize,
    amend_down_not_tail: u64,
    amend_up_not_tail: u64,
    level_overflow: u64,
    stp_makers_cancelled: u64,
    stp_aggressors_stopped: u64,
    stp_amend_events: u64,
    stp_trades_after_cancel: u64,
}

fn record(s: &Scenario, st: &mut Stats) {
    st.scenarios += 1;
    st.ops_len.push(s.ops.len());
    let mut resolver = Resolver::new(s);
    let mut book = ReferenceBook::with_limits(resolver.limits);
    let mut dense = DenseBook::with_config(
        resolver.limits,
        DenseConfig {
            window_ticks: 64,
            order_capacity: 16,
        },
    );
    let mut retired: Vec<OrderId> = Vec::new();
    let mut ever: Vec<OrderId> = Vec::new();
    let mut deep = false;
    for &op in &s.ops {
        for cmd in resolver.resolve(op, &book) {
            st.commands += 1;
            let before = book.clone();
            let mut ev = Vec::new();
            book.process(cmd, &mut ev);
            let mut scratch = Vec::new();
            dense.process(cmd, &mut scratch);
            let mut stp_seen = false;
            for e in &ev {
                match *e {
                    Event::Cancelled {
                        id,
                        reason: CancelReason::SelfTrade,
                        ..
                    } => {
                        stp_seen = true;
                        let incoming = match cmd {
                            Command::NewOrder { id, .. }
                            | Command::Amend { id, .. }
                            | Command::Cancel { id } => id,
                        };
                        if id == incoming {
                            st.stp_aggressors_stopped += 1;
                        } else {
                            st.stp_makers_cancelled += 1;
                        }
                        if matches!(cmd, Command::Amend { .. }) {
                            st.stp_amend_events += 1;
                        }
                    }
                    Event::Trade { .. } if stp_seen => st.stp_trades_after_cancel += 1,
                    _ => {}
                }
            }
            let trades = ev
                .iter()
                .filter(|e| matches!(e, Event::Trade { .. }))
                .count();
            let trade_levels = {
                let mut px: Vec<Price> = ev
                    .iter()
                    .filter_map(|e| match e {
                        Event::Trade { price, .. } => Some(*price),
                        _ => None,
                    })
                    .collect();
                px.dedup();
                px.len()
            };
            if let Some(Event::Rejected { reason, .. }) = ev.first() {
                let q = match cmd {
                    Command::NewOrder { qty, .. } => qty,
                    Command::Amend { new_qty, .. } => new_qty,
                    Command::Cancel { .. } => Qty(0),
                };
                if format!("{reason:?}") == "QtyTooLarge" && q <= resolver.limits.max_qty {
                    st.level_overflow += 1;
                }
                *st.rejects.entry(format!("{reason:?}")).or_default() += 1;
            }
            match cmd {
                Command::NewOrder {
                    id,
                    side,
                    kind,
                    qty,
                    ..
                } => {
                    if let OrderKind::Limit { price } = kind {
                        let bad_qty = qty.0 <= 0 || qty > resolver.limits.max_qty;
                        let bad_px = price.0 <= 0 || price > resolver.limits.max_price;
                        if bad_qty && bad_px {
                            st.double_invalid_new += 1;
                        }
                    }
                    if matches!(ev.first(), Some(Event::Accepted { .. })) {
                        if retired.contains(&id) {
                            st.id_reuse_accepted += 1;
                        }
                        match kind {
                            OrderKind::Limit { .. } => {
                                st.limits_accepted += 1;
                                if trades > 0 {
                                    st.limits_crossing += 1;
                                }
                                if trade_levels > 1 {
                                    st.limits_multi_level += 1;
                                }
                            }
                            OrderKind::Market => {
                                st.markets_accepted += 1;
                                let opp = before.side_total(side.opposite());
                                if opp == 0 {
                                    st.markets_empty_book += 1;
                                }
                                if i128::from(qty.0) == opp {
                                    st.markets_exact_exhaust += 1;
                                }
                                if ev.iter().any(|e| matches!(e, Event::Cancelled { .. })) {
                                    st.markets_no_liquidity += 1;
                                }
                            }
                        }
                    }
                }
                Command::Cancel { .. } => {
                    if ev.iter().any(|e| matches!(e, Event::Cancelled { .. })) {
                        st.cancels_ok += 1;
                    }
                }
                Command::Amend { id, new_qty, .. } => {
                    if let Some(Event::Amended {
                        price,
                        priority_kept,
                        ..
                    }) = ev.first()
                    {
                        let old = before.order(id).expect("amended order was live");
                        if *price == old.price {
                            if new_qty < old.qty {
                                st.amend_keep_down += 1;
                                let q = before.queue(old.side, old.price);
                                if q.len() == 1 {
                                    st.amend_keep_down_single += 1;
                                }
                                if q.last().map(|o| o.id) != Some(id) {
                                    st.amend_down_not_tail += 1;
                                }
                            } else if new_qty == old.qty {
                                st.amend_keep_same += 1;
                            } else {
                                st.amend_same_up += 1;
                                let q = before.queue(old.side, old.price);
                                if q.last().map(|o| o.id) != Some(id) {
                                    st.amend_up_not_tail += 1;
                                }
                            }
                            assert_eq!(*priority_kept, new_qty <= old.qty);
                        } else if trades > 0 {
                            st.amend_move_crossing += 1;
                            if book.order(id).is_none() {
                                st.amend_move_full_fill += 1;
                            }
                        } else {
                            st.amend_move_passive += 1;
                        }
                    }
                }
            }
            for o in &before.orders() {
                if book.order(o.id).is_none() && !retired.contains(&o.id) {
                    retired.push(o.id);
                }
            }
            for o in book.orders() {
                retired.retain(|r| *r != o.id);
                if !ever.contains(&o.id) {
                    ever.push(o.id);
                }
            }
            let d = book.depth(usize::MAX);
            for l in d.bids.iter().chain(&d.asks) {
                st.max_queue = st.max_queue.max(l.orders);
            }
            let lv = d.bids.len().max(d.asks.len());
            st.max_levels_side = st.max_levels_side.max(lv);
            st.max_orders = st.max_orders.max(book.order_count());
            if lv >= 10 {
                deep = true;
            }
        }
    }
    if deep {
        st.depth_ge_10 += 1;
    }
    st.recentres_total += dense.recentres();
    if dense.recentres() > 0 {
        st.scenarios_with_recentre += 1;
    }
}

fn pct(a: u64, b: u64) -> String {
    if b == 0 {
        "n/a".into()
    } else {
        format!("{a} ({:.1}%)", 100.0 * a as f64 / b as f64)
    }
}

#[test]
fn generator_reaches_interesting_regions() {
    let n: u32 = std::env::var("STATS_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256);
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    let strategy = scenario();
    let mut st = Stats::default();
    for _ in 0..n {
        let s = strategy.new_tree(&mut runner).expect("tree").current();
        record(&s, &mut st);
    }
    st.ops_len.sort_unstable();
    println!(
        "scenarios {}  commands {}  ops median {}",
        st.scenarios,
        st.commands,
        st.ops_len[st.ops_len.len() / 2]
    );
    println!(
        "limit accepted {}  crossing {}  multi-level sweep {}",
        st.limits_accepted,
        pct(st.limits_crossing, st.limits_accepted),
        pct(st.limits_multi_level, st.limits_accepted)
    );
    println!(
        "market accepted {}  no-liquidity remainder {}  exact exhaust {}  empty book {}",
        st.markets_accepted,
        pct(st.markets_no_liquidity, st.markets_accepted),
        st.markets_exact_exhaust,
        st.markets_empty_book
    );
    println!("amend same-px down {} (single-order level {})  same-px equal {}  same-px up {}  move passive {}  move crossing {} (fully filled {})", st.amend_keep_down, st.amend_keep_down_single, st.amend_keep_same, st.amend_same_up, st.amend_move_passive, st.amend_move_crossing, st.amend_move_full_fill);
    println!(
        "cancels ok {}  id reuse accepted {}  new with bad qty AND bad price {}",
        st.cancels_ok, st.id_reuse_accepted, st.double_invalid_new
    );
    println!("rejects {:?}", st.rejects);
    println!(
        "max levels/side {}  max orders {}  scenarios reaching >=10 levels {}",
        st.max_levels_side,
        st.max_orders,
        pct(st.depth_ge_10, st.scenarios)
    );
    println!(
        "max orders at one level {}  amend down not at tail {}  amend up not at tail {}  level-overflow rejects {}",
        st.max_queue, st.amend_down_not_tail, st.amend_up_not_tail, st.level_overflow
    );
    println!(
        "dense(64) recentres total {}  scenarios with >=1 {}",
        st.recentres_total,
        pct(st.scenarios_with_recentre, st.scenarios)
    );

    println!(
        "self-trade: makers cancelled {}  aggressors stopped {}  during amends {}  trades after a cancel {}",
        st.stp_makers_cancelled,
        st.stp_aggressors_stopped,
        st.stp_amend_events,
        st.stp_trades_after_cancel
    );
    // Self-trade prevention must be reached on every path: makers cancelled,
    // aggressors stopped, through amends, and matching that continues past a
    // cancelled maker (CancelOldest).
    for (what, n) in [
        ("makers cancelled", st.stp_makers_cancelled),
        ("aggressors stopped", st.stp_aggressors_stopped),
        ("amend self-trades", st.stp_amend_events),
        (
            "trades after a self-trade cancel",
            st.stp_trades_after_cancel,
        ),
    ] {
        assert!(
            n * 1000 >= st.commands,
            "{what}: only {n} in {} commands",
            st.commands
        );
    }

    // Amends of an order with others queued behind it are the ones where a
    // priority bug is observable; both directions must be common. Measured at
    // about 5-7% each of all applied amends; the floor leaves room for noise.
    let amends = st.amend_keep_down
        + st.amend_keep_same
        + st.amend_same_up
        + st.amend_move_passive
        + st.amend_move_crossing;
    for (what, n) in [
        ("down", st.amend_down_not_tail),
        ("up", st.amend_up_not_tail),
    ] {
        assert!(
            n * 100 >= amends * 2,
            "same-price amend {what} on a non-tail order: {} of applied amends",
            pct(n, amends)
        );
    }
}
