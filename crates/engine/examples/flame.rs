//! CPU flamegraphs of the matching hot path, one per book implementation.
//!
//! Replays the seeded command stream through `Book::process` on one thread
//! (no rings, no runtime, so the graph shows matching and nothing else) while
//! a sampling profiler records stacks, then writes an SVG flamegraph per book
//! and a `manifest.json` describing the run.
//!
//! ```text
//! cargo run -p engine --release --example flame -- <out dir> [commands] [rounds]
//! ```
//!
//! Linux only (the profiler samples with `SIGPROF`). `scripts/flamegraph.sh`
//! runs it in a container and writes to `web/public/flamegraphs/<version>/`.

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("flame: the sampling profiler needs Linux; run scripts/flamegraph.sh");
    std::process::exit(2);
}

#[cfg(unix)]
mod unix {
    use std::fmt::Write as _;
    use std::fs::{self, File};
    use std::path::Path;
    use std::time::Instant;

    use engine::replay::CommandGen;
    use engine::{BaselineBook, Book, Command, DenseBook};

    /// The determinism test's seed: the same stream the benchmarks use.
    const SEED: u64 = 0x7f4a_7c15_7469_636b;
    // Container kernels cap SIGPROF near 250 Hz; ask for what they deliver.
    const FREQUENCY_HZ: i32 = 250;

    struct Run {
        name: &'static str,
        title: &'static str,
        samples: usize,
        ns_per_command: f64,
    }

    fn profile<B: Book>(
        name: &'static str,
        title: &'static str,
        commands: &[Command],
        rounds: usize,
        out: &Path,
    ) -> Result<Run, Box<dyn std::error::Error>> {
        let guard = pprof::ProfilerGuardBuilder::default()
            .frequency(FREQUENCY_HZ)
            .blocklist(&["libc", "libgcc", "pthread", "vdso"])
            .build()?;
        let mut events = Vec::with_capacity(256);
        let start = Instant::now();
        for _ in 0..rounds {
            let mut book = B::with_limits(engine::Limits::default());
            for &cmd in commands {
                events.clear();
                book.process(cmd, &mut events);
            }
            std::hint::black_box(book.order_count());
        }
        let elapsed = start.elapsed();
        let report = guard.report().build()?;
        let samples: usize = report
            .data
            .values()
            .map(|&c| usize::try_from(c).unwrap_or(0))
            .sum();
        let mut options = pprof::flamegraph::Options::default();
        options.title = title.to_owned();
        options.subtitle = Some(format!(
            "{} commands x {rounds} rounds, {samples} samples at {FREQUENCY_HZ} Hz",
            commands.len()
        ));
        report.flamegraph_with_options(
            File::create(out.join(format!("{name}.svg")))?,
            &mut options,
        )?;
        let total = (commands.len() * rounds) as f64;
        Ok(Run {
            name,
            title,
            samples,
            ns_per_command: elapsed.as_nanos() as f64 / total,
        })
    }

    pub fn main() -> Result<(), Box<dyn std::error::Error>> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some(out) = args.first() else {
            eprintln!("usage: flame <out dir> [commands] [rounds]");
            std::process::exit(2);
        };
        let n: usize = args.get(1).map_or(Ok(1_000_000), |s| s.parse())?;
        let rounds: usize = args.get(2).map_or(Ok(100), |s| s.parse())?;
        let out = Path::new(out);
        fs::create_dir_all(out)?;
        let commands = CommandGen::generate(SEED, n);

        let runs = [
            profile::<BaselineBook>(
                "baseline",
                "Baseline book (BTreeMap of VecDeque levels)",
                &commands,
                rounds,
                out,
            )?,
            profile::<DenseBook>(
                "dense",
                "Dense book (tick array, slab, intrusive lists)",
                &commands,
                rounds,
                out,
            )?,
        ];

        let mut json = String::from("{\n");
        writeln!(json, "  \"version\": \"{}\",", env!("CARGO_PKG_VERSION"))?;
        writeln!(json, "  \"seed\": \"{SEED:#x}\",")?;
        writeln!(json, "  \"commands\": {n},")?;
        writeln!(json, "  \"rounds\": {rounds},")?;
        writeln!(json, "  \"frequency_hz\": {FREQUENCY_HZ},")?;
        json.push_str("  \"books\": [\n");
        for (i, r) in runs.iter().enumerate() {
            write!(
                json,
                "    {{\"name\": \"{}\", \"title\": \"{}\", \"svg\": \"{}.svg\", \"samples\": {}, \"ns_per_command\": {:.1}}}",
                r.name, r.title, r.name, r.samples, r.ns_per_command
            )?;
            json.push_str(if i + 1 < runs.len() { ",\n" } else { "\n" });
        }
        json.push_str("  ]\n}\n");
        fs::write(out.join("manifest.json"), &json)?;
        for r in &runs {
            println!(
                "{}: {} samples, {:.1} ns/command",
                r.name, r.samples, r.ns_per_command
            );
        }
        Ok(())
    }
}
