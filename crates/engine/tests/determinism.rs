//! Deterministic replay: one seeded command stream, written to an input log and
//! read back, run through the threaded engine twice and once directly through
//! `OrderBook::process`. All three output hashes must be identical.
//!
//! Release builds replay 1M commands (`cargo test -p engine --release
//! determinism`); debug builds, which check book invariants after every
//! command, replay a shorter prefix.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::time::Instant;

use engine::codec::{read_log, write_log, OutputHasher};
use engine::replay::CommandGen;
use engine::{spawn, Command, Depth, EngineConfig, Event, OrderBook, SeqEvent};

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

    fn finish(self, book: &OrderBook) -> RunResult {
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

fn run_threaded(commands: &[Command]) -> RunResult {
    let (mut tx, mut rx, thread) = spawn(EngineConfig::default()).expect("spawn engine");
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

fn run_direct(commands: &[Command]) -> RunResult {
    let mut book = OrderBook::new();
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
    let first = run_threaded(&commands);
    let threaded_time = t.elapsed();
    let second = run_threaded(&commands);
    let t = Instant::now();
    let direct = run_direct(&commands);
    let direct_time = t.elapsed();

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
    assert_eq!(first, second, "two threaded runs diverged");
    assert_eq!(first, direct, "threaded run diverged from direct run");
}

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
