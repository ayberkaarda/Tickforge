//! Writes a seeded command log, or replays one through the threaded engine and
//! prints the output hash.
//!
//! ```text
//! cargo run -p engine --release --example replay -- gen orders.log 1000000 42
//! cargo run -p engine --release --example replay -- run orders.log
//! ```

use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::process::ExitCode;
use std::time::Instant;

use engine::codec::{read_log, write_log, OutputHasher};
use engine::replay::CommandGen;
use engine::{spawn, EngineConfig};

fn usage() -> ExitCode {
    eprintln!("usage: replay gen <path> <count> <seed> | replay run <path>");
    ExitCode::from(2)
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, path, count, seed] if cmd == "gen" => {
            let commands = CommandGen::generate(seed.parse()?, count.parse()?);
            write_log(BufWriter::new(File::create(path)?), &commands)?;
            println!("wrote {} commands to {path}", commands.len());
        }
        [cmd, path] if cmd == "run" => {
            let commands = read_log(BufReader::new(File::open(path)?))?;
            let start = Instant::now();
            let (mut tx, mut rx, thread) = spawn(EngineConfig::default())?;
            let mut hasher = OutputHasher::new();
            let mut next = 0;
            while next < commands.len() {
                while next < commands.len() && tx.try_send(commands[next]).is_ok() {
                    next += 1;
                }
                rx.recv_batch(4096, |e| hasher.push(&e));
            }
            tx.shutdown();
            rx.drain_until_stopped(|e| hasher.push(&e));
            let exit = thread.join().map_err(|_| "engine thread panicked")?;
            println!(
                "{} commands -> {} events, last seq {}, hash {:#018x}, {:.3?}",
                commands.len(),
                hasher.events(),
                exit.engine.last_seq(),
                hasher.finish(),
                start.elapsed()
            );
        }
        _ => return Ok(usage()),
    }
    Ok(ExitCode::SUCCESS)
}
