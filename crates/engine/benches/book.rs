//! Order book micro benchmarks and replay throughput, baseline vs dense.
//!
//! ```text
//! cargo bench -p engine
//! cargo bench -p engine -- replay      # one group only
//! ```
//!
//! Every group runs the same input through [`BaselineBook`] and [`DenseBook`].
//!
//! The micro benches keep one warm book in steady state: 2,000 resting orders
//! over 50 levels a side. Each iteration times a batch of 1,000 commands (adds,
//! cancels of scattered queue positions, or market orders that fill one or two
//! makers) and then, untimed, restores the book, so every batch sees the same
//! state and the reported throughput is per command.
//!
//! The replay bench times 100,000 commands of the seeded generator stream
//! (limits, markets, cancels, amends and rejects) through a fresh book.

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use engine::replay::CommandGen;
use engine::{
    AccountId, BaselineBook, Book, Command, DenseBook, Event, OrderId, OrderKind, Price, Qty, Side,
    StpMode,
};

const MID: i64 = 10_000;
const RESTING: u64 = 2_000;
const BATCH: u64 = 1_000;
const REPLAY: usize = 100_000;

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

/// Passive price for the `i`-th order of a side: 1..=50 ticks off the mid.
fn passive(side: Side, i: u64) -> i64 {
    let offset = 1 + (i * 7 % 50) as i64;
    match side {
        Side::Buy => MID - offset,
        Side::Sell => MID + offset,
    }
}

fn side_of(i: u64) -> Side {
    if i.is_multiple_of(2) {
        Side::Buy
    } else {
        Side::Sell
    }
}

/// A book with `RESTING` orders of 10 lots, half a side, ids `1..=RESTING`.
fn seeded<B: Book>() -> B {
    let mut book = B::with_limits(engine::Limits::default());
    let mut out = Vec::with_capacity(16);
    for i in 1..=RESTING {
        out.clear();
        book.process(limit(i, side_of(i), passive(side_of(i), i), 10), &mut out);
    }
    book
}

fn run<B: Book>(book: &mut B, commands: &[Command], out: &mut Vec<Event>) {
    for &cmd in commands {
        out.clear();
        book.process(cmd, out);
    }
    black_box(out.len());
}

fn add_commands() -> Vec<Command> {
    (0..BATCH)
        .map(|k| {
            let id = RESTING + 1 + k;
            limit(id, side_of(k), passive(side_of(k), k + 3), 5)
        })
        .collect()
}

fn cancel_commands() -> Vec<Command> {
    // 7919 is coprime with RESTING, so this visits distinct ids in a scattered
    // order: queue positions are front, middle and back alike.
    (0..BATCH)
        .map(|k| Command::Cancel {
            id: OrderId(k * 7_919 % RESTING + 1),
        })
        .collect()
}

fn match_commands() -> Vec<Command> {
    (0..BATCH)
        .map(|k| Command::NewOrder {
            id: OrderId(RESTING + 1 + k),
            side: side_of(k),
            kind: OrderKind::Market,
            qty: Qty(15),
            account: AccountId(0),
            stp: StpMode::None,
        })
        .collect()
}

/// The ids `1..=RESTING` cancelled (unknown ones are rejected), then the
/// seeded orders added again: back to the [`seeded`] state with warm memory.
fn restore_commands() -> Vec<Command> {
    (1..=RESTING)
        .map(|id| Command::Cancel { id: OrderId(id) })
        .chain((1..=RESTING).map(|i| limit(i, side_of(i), passive(side_of(i), i), 10)))
        .collect()
}

fn steady<B: Book>(
    c: &mut Criterion,
    group: &str,
    name: &str,
    timed: &[Command],
    undo: &[Command],
) {
    let mut book = seeded::<B>();
    let mut out = Vec::with_capacity(1 << 12);
    // Bring slab, index and levels to their working size before measuring.
    for _ in 0..3 {
        run(&mut book, timed, &mut out);
        run(&mut book, undo, &mut out);
    }
    let mut g = c.benchmark_group(group);
    g.throughput(Throughput::Elements(timed.len() as u64));
    g.bench_function(name, |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let t = Instant::now();
                run(&mut book, timed, &mut out);
                total += t.elapsed();
                run(&mut book, undo, &mut out);
            }
            total
        });
    });
    g.finish();
}

fn bench_group(c: &mut Criterion, name: &str, timed: &[Command], undo: &[Command]) {
    steady::<BaselineBook>(c, name, "baseline", timed, undo);
    steady::<DenseBook>(c, name, "dense", timed, undo);
}

fn micro(c: &mut Criterion) {
    let adds = add_commands();
    let cancel_adds: Vec<Command> = adds
        .iter()
        .map(|cmd| match cmd {
            Command::NewOrder { id, .. } => Command::Cancel { id: *id },
            _ => unreachable!(),
        })
        .collect();
    bench_group(c, "add", &adds, &cancel_adds);
    bench_group(c, "cancel", &cancel_commands(), &restore_commands());
    bench_group(c, "match", &match_commands(), &restore_commands());
}

fn replay(c: &mut Criterion) {
    let commands = CommandGen::generate(0x7f4a_7c15_7469_636b, REPLAY);
    let mut group = c.benchmark_group("replay");
    group.throughput(Throughput::Elements(REPLAY as u64));
    group.sample_size(20);
    let mut out = Vec::with_capacity(1 << 16);
    group.bench_function("baseline", |b| {
        b.iter_batched_ref(
            BaselineBook::new,
            |book| run(book, &commands, &mut out),
            BatchSize::PerIteration,
        );
    });
    group.bench_function("dense", |b| {
        b.iter_batched_ref(
            DenseBook::new,
            |book| run(book, &commands, &mut out),
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3))
        .sample_size(50)
}

criterion_group! {
    name = benches;
    config = config();
    targets = micro, replay
}
criterion_main!(benches);
