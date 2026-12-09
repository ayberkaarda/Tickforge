//! Cost of window re-centres when the touch keeps jumping across the re-centre
//! threshold: an adversarial stream must not make the dense book much slower
//! than the baseline. Timing assertion, so it runs in release builds only:
//!
//! ```text
//! cargo test -p engine --release --test dense_recentre_cost -- --nocapture
//! ```
//!
//! Book: one bid at `MID`, a near ask at `MID + 2`, `dense` further bid levels
//! inside the window and `far` (at least one) ask levels well above it. One cycle is six
//! commands: cancel the near ask (the touch jumps half way to the far asks),
//! add a bid level outside the window (re-centre on the far touch), cancel it,
//! add the near ask back (fallback map), add the outside bid again (re-centre
//! back), cancel it. Two re-centres per cycle; each moves every occupied dense
//! level and splits/appends the whole fallback map.
//!
//! The same stream is run through `BaselineBook` for reference, and a control
//! stream that keeps the near ask resting (no re-centre) through `DenseBook`.
//! Without a re-centre rate limit this stream cost the dense book about 70x
//! the baseline at 1,000 occupied levels; the assertion is dense <= 3x
//! baseline, as a ratio of medians over several repetitions.

use std::hint::black_box;
use std::time::Instant;

use engine::{
    AccountId, BaselineBook, Book, Command, DenseBook, Event, OrderId, OrderKind, Price, Qty, Side,
    StpMode,
};

const MID: i64 = 100_000;
const CYCLES: u64 = 2_000;

fn limit(id: u64, side: Side, price: i64) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: OrderKind::Limit {
            price: Price(price),
        },
        qty: Qty(1),
        account: AccountId(0),
        stp: StpMode::None,
    }
}

fn cancel(id: u64) -> Command {
    Command::Cancel { id: OrderId(id) }
}

fn setup(dense: usize, far: usize) -> Vec<Command> {
    let mut cmds = vec![limit(1, Side::Buy, MID), limit(2, Side::Sell, MID + 2)];
    let mut id = 10;
    for k in 0..dense as i64 {
        cmds.push(limit(id, Side::Buy, MID - 1 - k));
        id += 1;
    }
    for k in 0..far as i64 {
        cmds.push(limit(id, Side::Sell, 4 * MID + 3 * k));
        id += 1;
    }
    cmds
}

fn thrash(cycles: u64) -> Vec<Command> {
    let outside = MID - 5_000;
    let mut cmds = Vec::new();
    for c in 0..cycles {
        let near = 1_000_000_000 + 2 * c;
        let probe = near + 1;
        cmds.extend([
            cancel(if c == 0 { 2 } else { near - 2 }),
            limit(probe, Side::Buy, outside),
            cancel(probe),
            limit(near, Side::Sell, MID + 2),
            limit(probe + 1_000_000_000, Side::Buy, outside),
            cancel(probe + 1_000_000_000),
        ]);
    }
    cmds
}

/// Same command mix without moving the touch: the near ask stays, the probe
/// bid is inside the window.
fn control(cycles: u64) -> Vec<Command> {
    let inside = MID - 500;
    let mut cmds = Vec::new();
    for c in 0..cycles {
        let near = 1_000_000_000 + 2 * c;
        let probe = near + 1;
        cmds.extend([
            limit(near, Side::Sell, MID + 3),
            limit(probe, Side::Buy, inside),
            cancel(probe),
            cancel(near),
            limit(probe + 1_000_000_000, Side::Buy, inside),
            cancel(probe + 1_000_000_000),
        ]);
    }
    cmds
}

fn time<B: Book>(book: &mut B, cmds: &[Command]) -> f64 {
    let mut out: Vec<Event> = Vec::with_capacity(64);
    let t = Instant::now();
    for &cmd in cmds {
        out.clear();
        book.process(cmd, &mut out);
    }
    black_box(&out);
    t.elapsed().as_nanos() as f64 / cmds.len() as f64
}

fn fresh<B: Book>(dense: usize, far: usize) -> B {
    let mut book = B::with_limits(engine::Limits::default());
    let mut out = Vec::new();
    for cmd in setup(dense, far) {
        book.process(cmd, &mut out);
    }
    book
}

const REPS: usize = 7;
const MAX_RATIO: f64 = 3.0;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[test]
#[cfg_attr(debug_assertions, ignore = "timing assertion; run in release")]
fn recentre_thrash_stays_close_to_baseline() {
    eprintln!(
        "dense_levels far_levels | dense_thrash ns/cmd (re-centres) | dense_control ns/cmd | baseline_thrash ns/cmd | ratio"
    );
    let cmds = thrash(CYCLES);
    let ctrl = control(CYCLES);
    for (dense_levels, far) in [
        (0, 1),
        (100, 100),
        (1_000, 1_000),
        (1_000, 10_000),
        (1_000, 100_000),
    ] {
        let (mut d, mut c, mut b) = (Vec::new(), Vec::new(), Vec::new());
        let mut recentres = 0;
        for _ in 0..REPS {
            let mut dense: DenseBook = fresh(dense_levels, far);
            let before = dense.recentres();
            d.push(time(&mut dense, &cmds));
            recentres = dense.recentres() - before;
            assert_eq!(dense.check_invariants(), Ok(()));
            let mut control_book: DenseBook = fresh(dense_levels, far);
            c.push(time(&mut control_book, &ctrl));
            let mut base: BaselineBook = fresh(dense_levels, far);
            b.push(time(&mut base, &cmds));
        }
        let (d, c, b) = (median(d), median(c), median(b));
        let ratio = d / b;
        eprintln!(
            "{dense_levels:>12} {far:>10} | {d:>12.0} ({recentres:>5}) | {c:>12.0} | {b:>12.0} | {ratio:.2}"
        );
        assert!(
            ratio <= MAX_RATIO,
            "dense {d:.0} ns/cmd vs baseline {b:.0} ns/cmd ({ratio:.2}x) at {dense_levels} dense / {far} far levels"
        );
    }
}
