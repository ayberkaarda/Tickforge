//! Load harness: pushes a seeded command stream through the threaded engine
//! runtime and reports orders/s plus per-command latency percentiles from an
//! HDR histogram.
//!
//! ```text
//! cargo run -p engine --release --example loadtest -- --book dense --mode closed
//! cargo run -p engine --release --example loadtest -- --book baseline --mode open --rate 1000000
//! ```
//!
//! Options: `--book dense|baseline`, `--mode closed|open`, `--commands N`
//! (default 1,000,000), `--warmup N` (default 100,000), `--rate N` (open loop,
//! commands per second, default 1,000,000), `--window N` (closed loop, most
//! commands in flight, default 1,024), `--idle spin|park` (engine idle
//! strategy: busy-spin, or the runtime default spin-then-park), `--seed S`, `--runs N` (repeat the
//! measurement on a fresh engine and report the median run: by orders/s in
//! closed loop, by p99 in open loop; default 1), `--markdown` (print one table
//! row instead of a report).
//!
//! Three threads: a producer feeds the engine's inbound ring, the engine thread
//! matches, and the main thread drains the outbound ring. The latency of a
//! command runs from its send time to the moment its first event (the ack or
//! reject; every event of a command is published together, after matching)
//! is read off the outbound ring.
//!
//! **Coordinated omission.** In closed-loop mode the producer keeps at most
//! `--window` commands in flight and sends the next one only when an earlier
//! one completes, stamping each command when it is actually sent. That finds
//! the maximum throughput, but when the engine stalls the producer stalls with
//! it, so the commands that *would* have been sent during the stall are never
//! measured and the stall shows up as one slow sample instead of many: the
//! percentiles are optimistic. In open-loop mode the producer follows a fixed
//! schedule (`--rate`), and each command's latency is measured from its
//! *intended* send time, so time spent waiting behind a stall (in the producer
//! or in a full ring) is charged to every command it delayed. Open-loop numbers
//! are the honest ones for a given offered load; they only make sense below the
//! maximum throughput, otherwise the queue grows without bound.

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use engine::replay::CommandGen;
use engine::{
    spawn_with, BaselineBook, Book, Command, CommandSender, DenseBook, EngineConfig, EventReceiver,
    IdleStrategy,
};
use hdrhistogram::Histogram;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Closed,
    Open,
}

#[derive(Debug, Clone)]
struct Options {
    book: String,
    mode: Mode,
    commands: usize,
    warmup: usize,
    rate: u64,
    window: u64,
    seed: u64,
    runs: usize,
    markdown: bool,
    idle: IdleStrategy,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            book: "dense".into(),
            mode: Mode::Closed,
            commands: 1_000_000,
            warmup: 100_000,
            rate: 1_000_000,
            window: 1_024,
            seed: 0x7f4a_7c15_7469_636b,
            runs: 1,
            idle: IdleStrategy::default(),
            markdown: false,
        }
    }
}

fn parse() -> Result<Options, String> {
    let mut o = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        if flag == "--markdown" {
            o.markdown = true;
            continue;
        }
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let num = |v: &str| {
            v.replace('_', "")
                .parse::<u64>()
                .map_err(|e| format!("{flag}: {e}"))
        };
        match flag.as_str() {
            "--book" => o.book = value,
            "--mode" => {
                o.mode = match value.as_str() {
                    "closed" => Mode::Closed,
                    "open" => Mode::Open,
                    other => return Err(format!("unknown mode {other}")),
                }
            }
            "--commands" => o.commands = num(&value)? as usize,
            "--warmup" => o.warmup = num(&value)? as usize,
            "--rate" => o.rate = num(&value)?.max(1),
            "--window" => o.window = num(&value)?.max(1),
            "--seed" => o.seed = num(&value)?,
            "--idle" => {
                o.idle = match value.as_str() {
                    "spin" => IdleStrategy::BusySpin,
                    "park" => IdleStrategy::default(),
                    other => return Err(format!("unknown idle strategy {other}")),
                }
            }
            "--runs" => o.runs = (num(&value)? as usize).max(1),
            other => return Err(format!("unknown option {other}")),
        }
    }
    if o.commands == 0 {
        return Err("--commands must be positive".into());
    }
    Ok(o)
}

struct Report {
    elapsed: Duration,
    histogram: Histogram<u64>,
    recentres: Option<u64>,
}

/// Sends the warm-up prefix and waits for all of it to be processed.
fn warm_up(tx: &mut CommandSender, rx: &mut EventReceiver, commands: &[Command]) {
    let mut next = 0;
    let mut last_seq = 0;
    while last_seq < commands.len() as u64 {
        while next < commands.len() && tx.try_send(commands[next]).is_ok() {
            next += 1;
        }
        rx.recv_batch(4096, |e| last_seq = e.seq);
    }
}

fn run<B: Book + Send + 'static>(o: &Options, recentres: fn(&B) -> Option<u64>) -> Report {
    let all = CommandGen::generate(o.seed, o.warmup + o.commands);
    let (warmup, measured) = all.split_at(o.warmup);
    let measured = measured.to_vec();

    let (mut tx, mut rx, engine) = spawn_with::<B>(EngineConfig {
        idle: o.idle,
        ..EngineConfig::default()
    })
    .expect("spawn engine");
    warm_up(&mut tx, &mut rx, warmup);

    let n = measured.len();
    let stamps: Arc<Vec<AtomicU64>> = Arc::new((0..n).map(|_| AtomicU64::new(0)).collect());
    let completed = Arc::new(AtomicU64::new(0));
    let epoch = Instant::now();
    let ns = move || epoch.elapsed().as_nanos() as u64;

    let producer = {
        let stamps = Arc::clone(&stamps);
        let completed = Arc::clone(&completed);
        let (mode, rate, window) = (o.mode, o.rate, o.window);
        thread::Builder::new()
            .name("loadtest-producer".into())
            .spawn(move || {
                let start = ns();
                for (j, &cmd) in measured.iter().enumerate() {
                    let stamp = match mode {
                        Mode::Open => {
                            // Intended send time: the schedule, not the clock.
                            let due = start + (j as u128 * 1_000_000_000 / u128::from(rate)) as u64;
                            while ns() < due {
                                std::hint::spin_loop();
                            }
                            due
                        }
                        Mode::Closed => {
                            while j as u64 - completed.load(Ordering::Acquire) >= window {
                                std::hint::spin_loop();
                            }
                            ns()
                        }
                    };
                    // Published before the command enters the ring; the ring's
                    // release/acquire chain makes it visible to the reader.
                    stamps[j].store(stamp, Ordering::Relaxed);
                    tx.send(cmd).expect("engine stopped early");
                }
                tx.shutdown();
                start
            })
            .expect("spawn producer")
    };

    let first_seq = o.warmup as u64 + 1;
    let mut histogram =
        Histogram::<u64>::new_with_bounds(1, 60_000_000_000, 3).expect("histogram bounds");
    let mut seen = o.warmup as u64;
    let mut last_at = 0;
    rx.drain_until_stopped(|e| {
        if e.seq > seen {
            let now = ns();
            seen = e.seq;
            let j = (e.seq - first_seq) as usize;
            let sent = stamps[j].load(Ordering::Relaxed);
            histogram.saturating_record(now.saturating_sub(sent).max(1));
            completed.store(seen - o.warmup as u64, Ordering::Release);
            last_at = now;
        }
    });
    let start = producer.join().expect("producer panicked");
    let exit = engine.join().expect("engine panicked");
    assert_eq!(
        seen,
        (o.warmup + n) as u64,
        "every command must produce an event"
    );
    Report {
        elapsed: Duration::from_nanos(last_at - start),
        histogram,
        recentres: recentres(exit.engine.book()),
    }
}

fn us(ns: u64) -> String {
    format!("{:.2}", ns as f64 / 1_000.0)
}

fn main() -> ExitCode {
    let o = match parse() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("loadtest: {e}");
            return ExitCode::from(2);
        }
    };
    let one: fn(&Options) -> Report = match o.book.as_str() {
        "dense" => |o| run::<DenseBook>(o, |b| Some(b.recentres())),
        "baseline" => |o| run::<BaselineBook>(o, |_| None),
        other => {
            eprintln!("loadtest: unknown book {other} (dense|baseline)");
            return ExitCode::from(2);
        }
    };
    let mut reports: Vec<Report> = (0..o.runs).map(|_| one(&o)).collect();
    match o.mode {
        Mode::Closed => reports.sort_by_key(|r| r.elapsed),
        Mode::Open => reports.sort_by_key(|r| r.histogram.value_at_quantile(0.99)),
    }
    let report = &reports[reports.len() / 2];
    let h = &report.histogram;
    let rate = o.commands as f64 / report.elapsed.as_secs_f64();
    let idle = match o.idle {
        IdleStrategy::BusySpin => "busy-spin".to_string(),
        IdleStrategy::SpinThenPark { spin_iters } => format!("spin {spin_iters} then park"),
    };
    let mode = match o.mode {
        Mode::Closed => format!("closed (window {})", o.window),
        Mode::Open => format!("open ({:.1}M/s target)", o.rate as f64 / 1e6),
    };
    if o.markdown {
        println!(
            "| {} | {mode} | {idle} | {} | {:.2}M | {} | {} | {} | {} |",
            o.book,
            o.commands,
            rate / 1e6,
            us(h.value_at_quantile(0.50)),
            us(h.value_at_quantile(0.99)),
            us(h.value_at_quantile(0.999)),
            us(h.max()),
        );
    } else {
        println!(
            "book {} | mode {mode} | idle {idle} | {} commands after {} warm-up | median of {} runs | {:.3?} | {:.0} orders/s",
            o.book, o.commands, o.warmup, o.runs, report.elapsed, rate
        );
        println!(
            "latency us: p50 {} p99 {} p99.9 {} max {} (mean {:.2}, n {})",
            us(h.value_at_quantile(0.50)),
            us(h.value_at_quantile(0.99)),
            us(h.value_at_quantile(0.999)),
            us(h.max()),
            h.mean() / 1_000.0,
            h.len(),
        );
        if let Some(r) = report.recentres {
            println!("dense window re-centres: {r}");
        }
    }
    ExitCode::SUCCESS
}
