//! Property tests: random command streams through the naive reference engine
//! (`reference/mod.rs`), `BaselineBook`, `DenseBook` and a `DenseBook` with a
//! 64-tick window.
//!
//! Properties checked after every command:
//!
//! 1. **Equivalence**: every book emits exactly the reference's events, and
//!    agrees with it on order count, best prices, full depth, every queue and
//!    every live order.
//! 2. **Invariants**: `check_invariants` holds for every book and the reference.
//! 3. **Conservation**: trades print at the maker's resting price; each maker
//!    loses exactly what it filled; an accepted order's quantity is split exactly
//!    into fills, a resting remainder and a cancelled market remainder; the total
//!    resting quantity changes by exactly what the command added or removed; and
//!    an L2 book rebuilt from `BookDelta` events alone equals the real depth.
//!    Quantity removed by self-trade prevention counts as cancelled: a resting
//!    maker loses its whole open quantity, an aggressor its remainder.
//! 5. **Self-trade prevention**: an aggressor with a mode other than `None`
//!    never trades with its own account; every maker it cancels was resting
//!    on the opposite side under that account; it is stopped only under
//!    `CancelNewest`/`CancelBoth`, and makers are cancelled only under
//!    `CancelOldest`/`CancelBoth`.
//! 4. **Determinism**: replaying the same commands into fresh books reproduces
//!    the event stream exactly.
//!
//! Streams come from `generator/mod.rs` (shared with `property_stats.rs`, which
//! measures what they reach). Ops name orders by position and prices by offset,
//! so a failure shrinks to a few readable steps; the failure message lists the
//! failing op prefix and the concrete commands.
//!
//! The rules themselves are specified in `docs/PROTOCOL.md` ("Matching rules");
//! `matching_rules.rs` pins the less obvious ones with hand-written cases.
//!
//! Case count: 256 in debug builds, 2048 in release; `PROPTEST_CASES` overrides it.
//! Failing seeds are saved in `proptest-regressions/property.txt` (relative to
//! the crate) and replayed before new cases.

mod generator;
mod reference;

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use engine::{
    AccountId, BaselineBook, Book, CancelReason, Command, DenseBook, DenseConfig, Event, Limits,
    OrderId, OrderKind, Price, Qty, Side, StpMode,
};
use generator::{scenario, side_name, stp_name, Op, Resolver, Scenario};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use reference::ReferenceBook;

// ------------------------------------------------------------------ engines

/// The books under test, each with the scenario's limits.
fn books(limits: Limits) -> Vec<(&'static str, Box<dyn Book>)> {
    vec![
        ("baseline", Box::new(BaselineBook::with_limits(limits))),
        ("dense", Box::new(DenseBook::with_limits(limits))),
        (
            "dense(64)",
            Box::new(DenseBook::with_config(
                limits,
                DenseConfig {
                    window_ticks: 64,
                    order_capacity: 16,
                },
            )),
        ),
    ]
}

/// The commands applied so far, one per line, for failure messages.
fn script(cmds: &[Command]) -> String {
    let mut s = String::from(
        "
commands:
",
    );
    for (i, c) in cmds.iter().enumerate() {
        s.push_str(&format!(
            "  {i:>3}: {}
",
            show(c)
        ));
    }
    s
}

/// Failure context: the ops up to and including the failing one, then the
/// concrete commands. Shrinking removes ops in a single pass, so a shrunk input
/// can still carry trailing ops that never ran; this prefix is the real
/// minimal reproduction.
fn trace(ops: &[Op], cmds: &[Command]) -> String {
    let mut s = String::from(
        "
failing prefix:
",
    );
    for (i, op) in ops.iter().enumerate() {
        s.push_str(&format!(
            "  {i:>3}: {op:?}
"
        ));
    }
    s + &script(cmds)
}

/// Run one command, turning a panic inside the book into an error message.
fn process_caught(book: &mut dyn Book, cmd: Command) -> Result<Vec<Event>, String> {
    let mut out = Vec::new();
    catch_unwind(AssertUnwindSafe(|| book.process(cmd, &mut out))).map_err(|p| {
        p.downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|m| (*m).to_owned()))
            .unwrap_or_else(|| "non-string panic".to_owned())
    })?;
    Ok(out)
}

fn show(c: &Command) -> String {
    match *c {
        Command::NewOrder {
            id,
            side,
            kind: OrderKind::Limit { price },
            qty,
            account,
            stp,
        } => format!(
            "new #{} {} {} @ {} acct={} stp={}",
            id.0,
            side_name(side),
            qty.0,
            price.0,
            account.0,
            stp_name(stp)
        ),
        Command::NewOrder {
            id,
            side,
            kind: OrderKind::Market,
            qty,
            account,
            stp,
        } => format!(
            "new #{} {} {} @ market acct={} stp={}",
            id.0,
            side_name(side),
            qty.0,
            account.0,
            stp_name(stp)
        ),
        Command::Cancel { id } => format!("cancel #{}", id.0),
        Command::Amend {
            id,
            new_price,
            new_qty,
        } => match new_price {
            Some(p) => format!("amend #{} -> {} @ {}", id.0, new_qty.0, p.0),
            None => format!("amend #{} -> {} @ same", id.0, new_qty.0),
        },
    }
}

/// Resolve a scenario into concrete commands, running them through the
/// reference engine as it goes (resolution depends on the book's state).
fn resolve_all(s: &Scenario) -> (Vec<Command>, Vec<Event>) {
    let mut resolver = Resolver::new(s);
    let mut reference = ReferenceBook::with_limits(resolver.limits);
    let (mut cmds, mut events) = (Vec::new(), Vec::new());
    for &op in &s.ops {
        for cmd in resolver.resolve(op, &reference) {
            reference.process(cmd, &mut events);
            cmds.push(cmd);
        }
    }
    (cmds, events)
}

// ---------------------------------------------------------------- properties

/// Properties 1-3 for one scenario.
fn check_scenario(s: &Scenario) -> Result<(), TestCaseError> {
    let mut resolver = Resolver::new(s);
    let limits = resolver.limits;
    let mut reference = ReferenceBook::with_limits(limits);
    let mut books = books(limits);
    let mut l2: BTreeMap<(bool, Price), Qty> = BTreeMap::new();
    let mut done: Vec<Command> = Vec::new();

    for (k, &op) in s.ops.iter().enumerate() {
        for cmd in resolver.resolve(op, &reference) {
            done.push(cmd);
            let ctx = || trace(&s.ops[..=k], &done);
            let before = reference.clone();
            let mut want = Vec::new();
            reference.process(cmd, &mut want);
            if let Err(e) = reference.check_invariants() {
                return Err(TestCaseError::fail(format!(
                    "reference invariant: {e}{}",
                    ctx()
                )));
            }

            // (1) equivalence and (2) invariants.
            for (name, book) in &mut books {
                let got = process_caught(&mut **book, cmd)
                    .map_err(|e| TestCaseError::fail(format!("{name} panicked: {e}{}", ctx())))?;
                prop_assert_eq!(&got, &want, "{} events differ{}", name, ctx());
                if let Err(e) = book.check_invariants() {
                    return Err(TestCaseError::fail(format!(
                        "{name} invariant: {e}{}",
                        ctx()
                    )));
                }
                compare_state(name, &**book, &reference)
                    .map_err(|e| TestCaseError::fail(format!("{name} state: {e}{}", ctx())))?;
            }

            // (3) conservation and (5) self-trade prevention.
            conservation(cmd, &want, &before, &reference)
                .map_err(|e| TestCaseError::fail(format!("conservation: {e}{}", ctx())))?;
            self_trade(cmd, &want, &before)
                .map_err(|e| TestCaseError::fail(format!("self-trade: {e}{}", ctx())))?;
            for e in &want {
                if let Event::BookDelta { side, price, qty } = *e {
                    let key = (side == Side::Buy, price);
                    if qty.0 == 0 {
                        l2.remove(&key);
                    } else {
                        l2.insert(key, qty);
                    }
                }
            }
            let depth = reference.depth(usize::MAX);
            let mut rebuilt: BTreeMap<(bool, Price), Qty> = BTreeMap::new();
            for l in &depth.bids {
                rebuilt.insert((true, l.price), l.qty);
            }
            for l in &depth.asks {
                rebuilt.insert((false, l.price), l.qty);
            }
            prop_assert_eq!(&l2, &rebuilt, "L2 from deltas != book{}", ctx());
        }
    }
    Ok(())
}

/// A book's observable state must equal the reference's.
fn compare_state(name: &str, book: &dyn Book, reference: &ReferenceBook) -> Result<(), String> {
    if book.order_count() != reference.order_count() {
        return Err(format!(
            "order count {} != reference {}",
            book.order_count(),
            reference.order_count()
        ));
    }
    if book.best_bid() != reference.best_bid() || book.best_ask() != reference.best_ask() {
        return Err(format!(
            "{name} touch {:?}/{:?} != reference {:?}/{:?}",
            book.best_bid(),
            book.best_ask(),
            reference.best_bid(),
            reference.best_ask()
        ));
    }
    let depth = reference.depth(usize::MAX);
    if book.depth(usize::MAX) != depth {
        return Err(format!(
            "depth {:?} != reference {depth:?}",
            book.depth(usize::MAX)
        ));
    }
    // The snapshot listing (M1) must be the reference's, order for order.
    let resting = Book::resting_orders(reference);
    if book.resting_orders() != resting {
        return Err(format!(
            "{name} resting orders {:?} != reference {resting:?}",
            book.resting_orders()
        ));
    }
    for (side, levels) in [(Side::Buy, &depth.bids), (Side::Sell, &depth.asks)] {
        for l in levels {
            let (got, want) = (book.queue(side, l.price), reference.queue(side, l.price));
            if got != want {
                return Err(format!("queue {side:?} {}: {got:?} != {want:?}", l.price.0));
            }
        }
    }
    for o in reference.orders() {
        if book.order(o.id) != reference.order(o.id) {
            return Err(format!("order #{}: {:?}", o.id.0, book.order(o.id)));
        }
    }
    Ok(())
}

/// Quantity bookkeeping for one command, from its events and the reference
/// book before and after it.
fn conservation(
    cmd: Command,
    events: &[Event],
    before: &ReferenceBook,
    after: &ReferenceBook,
) -> Result<(), String> {
    let total = |b: &ReferenceBook| b.side_total(Side::Buy) + b.side_total(Side::Sell);
    let incoming_id = match cmd {
        Command::NewOrder { id, .. } | Command::Amend { id, .. } | Command::Cancel { id } => id,
    };
    // Self-trade cancels: resting makers lose their open quantity (taken out
    // of the book), the aggressor drops its remainder (never rests).
    let mut stp_makers: i128 = 0;
    let mut stp_dropped: i128 = 0;
    for e in events {
        if let Event::Cancelled {
            id,
            remaining,
            reason: CancelReason::SelfTrade,
        } = *e
        {
            if id == incoming_id {
                stp_dropped += i128::from(remaining.0);
            } else {
                let was = before.order(id).ok_or_else(|| {
                    format!("self-trade cancel of #{} that was not resting", id.0)
                })?;
                if was.qty != remaining || after.order(id).is_some() {
                    return Err(format!(
                        "self-trade cancel of #{}: remaining {} but it had {}",
                        id.0, remaining.0, was.qty.0
                    ));
                }
                stp_makers += i128::from(remaining.0);
            }
        }
    }
    let mut traded: i128 = 0;
    let mut maker_fills: BTreeMap<OrderId, i64> = BTreeMap::new();
    let mut taker: Option<OrderId> = None;

    for e in events {
        if let Event::Trade {
            maker_id,
            taker_id,
            price,
            qty,
            aggressor,
        } = *e
        {
            let maker = before
                .order(maker_id)
                .ok_or_else(|| format!("maker #{} was not resting", maker_id.0))?;
            if maker.price != price {
                return Err(format!(
                    "trade at {} but maker rests at {}",
                    price.0, maker.price.0
                ));
            }
            if maker.side != aggressor.opposite() {
                return Err(format!("maker #{} is on the aggressor's side", maker_id.0));
            }
            if qty.0 <= 0 || taker.is_some_and(|t| t != taker_id) {
                return Err(format!("bad trade {e:?}"));
            }
            taker = Some(taker_id);
            traded += i128::from(qty.0);
            *maker_fills.entry(maker_id).or_default() += qty.0;
        }
    }

    // Each maker lost exactly what it filled.
    for (&id, &filled) in &maker_fills {
        let was = before.order(id).map_or(0, |o| o.qty.0);
        let now = after.order(id).map_or(0, |o| o.qty.0);
        if was - filled != now {
            return Err(format!(
                "maker #{}: {was} - {filled} filled != {now} left",
                id.0
            ));
        }
    }

    let rested = |id: OrderId| i128::from(after.order(id).map_or(0, |o| o.qty.0));
    let (expected_total, incoming) = match (cmd, events.first()) {
        (_, Some(Event::Rejected { .. })) => {
            if events.len() != 1 {
                return Err("a reject must be the only event".into());
            }
            (total(before), None)
        }
        (Command::NewOrder { id, qty, .. }, Some(Event::Accepted { .. })) => {
            let dropped: i128 = events
                .iter()
                .filter_map(|e| match *e {
                    Event::Cancelled {
                        remaining,
                        reason: CancelReason::NoLiquidity,
                        ..
                    } => Some(i128::from(remaining.0)),
                    _ => None,
                })
                .sum();
            let dropped = dropped + stp_dropped;
            if traded + rested(id) + dropped != i128::from(qty.0) {
                return Err(format!(
                    "order #{}: {traded} traded + {} rested + {dropped} dropped != {}",
                    id.0,
                    rested(id),
                    qty.0
                ));
            }
            (total(before) - traded - stp_makers + rested(id), Some(id))
        }
        (Command::Cancel { id }, Some(_)) => {
            let was = before.order(id).map_or(0, |o| o.qty.0);
            (total(before) - i128::from(was), None)
        }
        (Command::Amend { id, new_qty, .. }, Some(_)) => {
            let was = i128::from(before.order(id).map_or(0, |o| o.qty.0));
            if traded + rested(id) + stp_dropped != i128::from(new_qty.0) {
                return Err(format!(
                    "amend #{}: {traded} traded + {} rested + {stp_dropped} dropped != {}",
                    id.0,
                    rested(id),
                    new_qty.0
                ));
            }
            (
                total(before) - was - traded - stp_makers + rested(id),
                Some(id),
            )
        }
        (_, None) => return Err("no events".into()),
        (_, Some(e)) => return Err(format!("unexpected first event {e:?}")),
    };
    if taker.is_some() && taker != incoming {
        return Err(format!(
            "trades name taker {taker:?}, command is {incoming:?}"
        ));
    }
    if total(after) != expected_total {
        return Err(format!(
            "resting total {} != expected {expected_total}",
            total(after)
        ));
    }
    Ok(())
}

/// Property 5 for one command: the aggressor's mode is honoured exactly.
fn self_trade(cmd: Command, events: &[Event], before: &ReferenceBook) -> Result<(), String> {
    if matches!(events.first(), Some(Event::Rejected { .. })) {
        return Ok(());
    }
    let resting = |id: OrderId| before.orders().into_iter().find(|o| o.id == id);
    let (id, side, account, stp) = match cmd {
        Command::NewOrder {
            id,
            side,
            account,
            stp,
            ..
        } => (id, side, account, stp),
        Command::Amend { id, .. } => match resting(id) {
            Some(o) => (id, o.side, o.account, o.stp),
            None => return Ok(()),
        },
        Command::Cancel { .. } => return Ok(()),
    };
    let mut stopped = false;
    for e in events {
        match *e {
            Event::Trade { maker_id, .. } => {
                let maker: AccountId = resting(maker_id)
                    .map(|o| o.account)
                    .ok_or_else(|| format!("maker #{} was not resting", maker_id.0))?;
                if stopped {
                    return Err("trade after the aggressor was stopped".into());
                }
                if stp != StpMode::None && maker == account {
                    return Err(format!("#{} traded with own order #{}", id.0, maker_id.0));
                }
            }
            Event::Cancelled {
                id: cancelled,
                reason: CancelReason::SelfTrade,
                ..
            } if cancelled == id => {
                if !matches!(stp, StpMode::CancelNewest | StpMode::CancelBoth) {
                    return Err(format!("#{} stopped under {stp:?}", id.0));
                }
                stopped = true;
            }
            Event::Cancelled {
                id: maker_id,
                reason: CancelReason::SelfTrade,
                ..
            } => {
                let maker = resting(maker_id)
                    .ok_or_else(|| format!("cancelled maker #{} was not resting", maker_id.0))?;
                if maker.account != account || maker.side != side.opposite() {
                    return Err(format!(
                        "cancelled #{} is not an own opposite order",
                        maker_id.0
                    ));
                }
                if !matches!(stp, StpMode::CancelOldest | StpMode::CancelBoth) {
                    return Err(format!("maker #{} cancelled under {stp:?}", maker_id.0));
                }
                if stopped {
                    return Err("maker cancelled after the aggressor was stopped".into());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Property 4: the same commands, replayed into fresh books, give the same events.
fn check_replay(s: &Scenario) -> Result<(), TestCaseError> {
    let (cmds, recorded) = resolve_all(s);
    let limits = s.limits.limits();
    let mut again = ReferenceBook::with_limits(limits);
    let mut replayed = Vec::new();
    for &cmd in &cmds {
        again.process(cmd, &mut replayed);
    }
    prop_assert_eq!(
        &replayed,
        &recorded,
        "reference replay differs{}",
        script(&cmds)
    );
    for _ in 0..2 {
        for (name, mut book) in books(limits) {
            let mut out = Vec::new();
            for &cmd in &cmds {
                book.process(cmd, &mut out);
            }
            prop_assert_eq!(&out, &recorded, "{} replay differs{}", name, script(&cmds));
        }
    }
    Ok(())
}

fn cases() -> u32 {
    let default = if cfg!(debug_assertions) { 256 } else { 2048 };
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        max_shrink_iters: 20_000,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/property.txt",
        ))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn books_match_reference_event_for_event(s in scenario()) {
        check_scenario(&s)?;
    }

    #[test]
    fn replay_is_deterministic(s in scenario()) {
        check_replay(&s)?;
    }
}
