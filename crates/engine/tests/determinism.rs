//! Deterministic replay: one seeded command stream, written to an input log and
//! read back, run through the threaded engine twice and once directly through
//! `Book::process`. All output hashes must be identical.
//!
//! The same stream also drives a differential test of the two book
//! implementations: the baseline `BTreeMap` book and the dense book (with its
//! default window, and with a tiny window that forces the fallback map and
//! constant re-centring) must emit exactly the same events for every command.
//!
//! Release builds replay 1M commands (`cargo test -p engine --release
//! determinism`) and check the pinned output hash; debug builds, which check
//! book invariants after every command, replay a shorter prefix.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::time::Instant;

use engine::codec::{read_log, write_log, OutputHasher};
use engine::replay::CommandGen;
use engine::{
    spawn_with, BaselineBook, Book, CancelReason, Command, DenseBook, DenseConfig, Depth,
    EngineConfig, Event, Limits, SeqEvent,
};

const SEED: u64 = 0x7f4a_7c15_7469_636b;
const COMMANDS: usize = if cfg!(debug_assertions) {
    20_000
} else {
    1_000_000
};

#[derive(Debug, PartialEq, Eq)]
struct RunResult {
    hash: u64,
    events: u64,
    trades: u64,
    last_seq: u64,
    depth: Depth,
    resting: usize,
}

/// Checks each event's seq continues the stream without gaps and hashes it.
struct Collector {
    hasher: OutputHasher,
    trades: u64,
    last_seq: u64,
}

impl Collector {
    fn new() -> Self {
        Self {
            hasher: OutputHasher::new(),
            trades: 0,
            last_seq: 0,
        }
    }

    fn push(&mut self, e: SeqEvent) {
        let ok = if self.last_seq == 0 {
            e.seq == 1
        } else {
            e.seq == self.last_seq || e.seq == self.last_seq + 1
        };
        assert!(
            ok,
            "sequence gap: {} after {} (the stream must start at 1)",
            e.seq, self.last_seq
        );
        self.last_seq = e.seq;
        if matches!(e.event, Event::Trade { .. }) {
            self.trades += 1;
        }
        self.hasher.push(&e);
    }

    fn finish<B: Book>(self, book: &B) -> RunResult {
        RunResult {
            hash: self.hasher.finish(),
            events: self.hasher.events(),
            trades: self.trades,
            last_seq: self.last_seq,
            depth: book.depth(20),
            resting: book.order_count(),
        }
    }
}

fn run_threaded<B: Book + Send + 'static>(commands: &[Command]) -> RunResult {
    let (mut tx, mut rx, thread) = spawn_with::<B>(EngineConfig::default()).expect("spawn engine");
    let mut out = Collector::new();
    let mut next = 0;
    // One client thread both feeds and drains, so it must never block on a full
    // inbound ring while the engine waits on a full outbound ring.
    while next < commands.len() {
        while next < commands.len() && tx.try_send(commands[next]).is_ok() {
            next += 1;
        }
        rx.recv_batch(4096, |e| out.push(e));
    }
    tx.shutdown();
    rx.drain_until_stopped(|e| out.push(e));
    let exit = thread.join().expect("engine thread panicked");
    assert_eq!(exit.engine.last_seq(), commands.len() as u64);
    out.finish(exit.engine.book())
}

fn run_direct<B: Book>(mut book: B, commands: &[Command]) -> RunResult {
    let mut out = Collector::new();
    let mut events = Vec::new();
    for (i, &cmd) in commands.iter().enumerate() {
        events.clear();
        book.process(cmd, &mut events);
        let seq = i as u64 + 1;
        for &event in &events {
            out.push(SeqEvent { seq, event });
        }
    }
    out.finish(&book)
}

#[test]
fn determinism_replay_of_input_log_gives_identical_output() {
    let generated = CommandGen::generate(SEED, COMMANDS);

    let path =
        std::env::temp_dir().join(format!("tickforge-determinism-{}.log", std::process::id()));
    write_log(
        BufWriter::new(File::create(&path).expect("create log")),
        &generated,
    )
    .expect("write log");
    let log_bytes = fs::metadata(&path).expect("stat log").len();
    let commands = read_log(BufReader::new(File::open(&path).expect("open log"))).expect("read");
    fs::remove_file(&path).ok();
    assert_eq!(commands, generated, "log round trip changed the stream");

    let t = Instant::now();
    let first = run_threaded::<DenseBook>(&commands);
    let threaded_time = t.elapsed();
    let second = run_threaded::<BaselineBook>(&commands);
    let t = Instant::now();
    let direct = run_direct(DenseBook::new(), &commands);
    let direct_time = t.elapsed();
    let baseline_direct = run_direct(BaselineBook::new(), &commands);

    println!(
        "determinism: {} commands ({} log bytes) -> {} events, {} trades, {} resting; \
         hash {:#018x}; threaded run {:.3?}, direct run {:.3?}",
        commands.len(),
        log_bytes,
        first.events,
        first.trades,
        first.resting,
        first.hash,
        threaded_time,
        direct_time,
    );

    assert_eq!(first.last_seq, commands.len() as u64);
    assert!(
        first.trades > commands.len() as u64 / 50,
        "stream too quiet"
    );
    assert!(first.resting > 0);
    assert_eq!(first, second, "threaded dense and baseline runs diverged");
    assert_eq!(first, direct, "threaded run diverged from direct run");
    assert_eq!(first, baseline_direct, "direct baseline run diverged");
    if COMMANDS == 1_000_000 {
        assert_eq!(first.hash, PINNED_OUTPUT_HASH, "got {:#018x}", first.hash);
    }
}

/// Every command of the seeded stream yields exactly the same events from the
/// baseline book, the dense book and a dense book with a 64-tick window.
#[test]
fn determinism_books_are_event_identical() {
    let commands = CommandGen::generate(SEED, COMMANDS);
    let mut baseline = BaselineBook::new();
    let mut dense = DenseBook::new();
    let mut narrow = DenseBook::with_config(
        Limits::default(),
        DenseConfig {
            window_ticks: 64,
            order_capacity: 16,
        },
    );
    let mut hashes = [
        OutputHasher::new(),
        OutputHasher::new(),
        OutputHasher::new(),
    ];
    let (mut want, mut got, mut got_narrow) = (Vec::new(), Vec::new(), Vec::new());
    for (i, &cmd) in commands.iter().enumerate() {
        want.clear();
        got.clear();
        got_narrow.clear();
        baseline.process(cmd, &mut want);
        dense.process(cmd, &mut got);
        narrow.process(cmd, &mut got_narrow);
        assert_eq!(got, want, "dense book diverged at command {i}: {cmd:?}");
        assert_eq!(
            got_narrow, want,
            "narrow dense book diverged at command {i}: {cmd:?}"
        );
        let seq = i as u64 + 1;
        for (hasher, events) in hashes.iter_mut().zip([&want, &got, &got_narrow]) {
            for &event in events {
                hasher.push(&SeqEvent { seq, event });
            }
        }
    }
    let [baseline_hash, dense_hash, narrow_hash] = hashes.map(|h| h.finish());
    println!(
        "differential: {} commands; baseline {baseline_hash:#018x}, dense {dense_hash:#018x}, \
         narrow dense {narrow_hash:#018x} ({} re-centres, {} fallback levels at the end); \
         dense default window re-centred {} times",
        commands.len(),
        narrow.recentres(),
        narrow.far_levels(),
        dense.recentres(),
    );
    assert_eq!(dense_hash, baseline_hash);
    assert_eq!(narrow_hash, baseline_hash);
    assert_eq!(dense.depth(usize::MAX), baseline.depth(usize::MAX));
    assert_eq!(narrow.depth(usize::MAX), baseline.depth(usize::MAX));
    if COMMANDS == 1_000_000 {
        assert!(
            narrow.recentres() > 10,
            "the narrow window should re-centre"
        );
        assert_eq!(baseline_hash, PINNED_OUTPUT_HASH);
    }
}

/// The same seed with orders spread over four accounts and random self-trade
/// modes (ADR 0004): the log round-trips, and the threaded dense book, the
/// direct baseline book and a 64-tick dense book agree on every event.
#[test]
fn determinism_self_trade_stream_is_identical_across_books() {
    let generated: Vec<Command> = CommandGen::new(SEED)
        .with_self_trade(4)
        .take(COMMANDS)
        .collect();
    let mut bytes = Vec::new();
    write_log(&mut bytes, &generated).expect("write log");
    let commands = read_log(bytes.as_slice()).expect("read log");
    assert_eq!(commands, generated, "log round trip changed the stream");

    let threaded = run_threaded::<DenseBook>(&commands);
    let baseline = run_direct(BaselineBook::new(), &commands);
    let narrow = run_direct(
        DenseBook::with_config(
            Limits::default(),
            DenseConfig {
                window_ticks: 64,
                order_capacity: 16,
            },
        ),
        &commands,
    );
    let mut book = DenseBook::new();
    let mut events = Vec::new();
    for &cmd in &commands {
        book.process(cmd, &mut events);
    }
    let self_trades = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::Cancelled {
                    reason: CancelReason::SelfTrade,
                    ..
                }
            )
        })
        .count();
    println!(
        "self-trade stream: {} commands -> {} events, {} trades, {self_trades} self-trade cancels; \
         hash {:#018x}",
        commands.len(),
        threaded.events,
        threaded.trades,
        threaded.hash,
    );
    assert!(self_trades > commands.len() / 200, "too few self-trades");
    assert_eq!(
        threaded, baseline,
        "threaded dense and direct baseline diverged"
    );
    assert_eq!(threaded, narrow, "narrow dense book diverged");
    if COMMANDS == 1_000_000 {
        assert_eq!(
            threaded.hash, PINNED_SELF_TRADE_HASH,
            "got {:#018x}",
            threaded.hash
        );
    }
}

/// Output hash of the 1M-command self-trade stream.
const PINNED_SELF_TRADE_HASH: u64 = 0xcdc8_8bd3_34aa_b686;

/// Output hash of the 1M-command stream, recorded with the baseline book in P2.
const PINNED_OUTPUT_HASH: u64 = 0x9b98_f41b_573b_c4c5;

#[test]
fn determinism_generator_stream_is_pinned() {
    // Guards against accidental changes to the PRNG or the generator: a changed
    // stream silently invalidates every recorded log and hash.
    let mut bytes = Vec::new();
    write_log(&mut bytes, &CommandGen::generate(SEED, 10_000)).unwrap();
    let mut h = engine::codec::Fnv1a::new();
    h.write(&bytes);
    assert_eq!(h.finish(), PINNED_STREAM_HASH, "got {:#018x}", h.finish());
}

const PINNED_STREAM_HASH: u64 = 0x4e9f_0ab4_9771_cd76;
