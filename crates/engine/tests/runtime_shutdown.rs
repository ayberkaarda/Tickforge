//! Threaded runtime behaviour at the edges: tiny rings, every way of stopping,
//! exact sequence coverage, and log decoding of damaged or hostile input.

use std::collections::BTreeMap;
use std::thread;

use engine::codec::{decode_command, encode_command, read_log, write_log, LOG_MAGIC};
use engine::replay::CommandGen;
use engine::{spawn, Command, EngineConfig, OrderBook, SeqEvent};

const SEED: u64 = 0x5eed_0000_0000_0042;

fn small(inbound: usize, outbound: usize, batch: usize) -> EngineConfig {
    EngineConfig {
        inbound_capacity: inbound,
        outbound_capacity: outbound,
        batch,
        ..EngineConfig::default()
    }
}

/// Events per sequence number from a direct, single-threaded run.
fn reference(commands: &[Command]) -> Vec<SeqEvent> {
    let mut book = OrderBook::new();
    let mut out = Vec::new();
    let mut scratch = Vec::new();
    for (i, &cmd) in commands.iter().enumerate() {
        scratch.clear();
        book.process(cmd, &mut scratch);
        for &event in &scratch {
            out.push(SeqEvent {
                seq: i as u64 + 1,
                event,
            });
        }
    }
    out
}

/// Feeds from one thread, drains on another, stops by `stop`.
fn run_split(commands: Vec<Command>, config: EngineConfig, stop_by_drop: bool) -> Vec<SeqEvent> {
    let (mut tx, mut rx, engine) = spawn(config).unwrap();
    let n = commands.len() as u64;
    let feeder = thread::spawn(move || {
        for cmd in commands {
            tx.send(cmd).expect("engine alive");
        }
        if stop_by_drop {
            drop(tx);
        } else {
            tx.shutdown();
        }
    });
    let mut events = Vec::new();
    rx.drain_until_stopped(|e| events.push(e));
    feeder.join().unwrap();
    let exit = engine.join().unwrap();
    assert_eq!(exit.engine.last_seq(), n);
    events
}

fn assert_exact_sequence(events: &[SeqEvent], n: u64) {
    let mut per_seq: BTreeMap<u64, usize> = BTreeMap::new();
    let mut last = 0;
    for e in events {
        assert!(
            e.seq >= last,
            "sequence went backwards: {} after {last}",
            e.seq
        );
        *per_seq.entry(e.seq).or_default() += 1;
        last = e.seq;
    }
    let seqs: Vec<u64> = per_seq.keys().copied().collect();
    assert_eq!(seqs, (1..=n).collect::<Vec<_>>(), "missing or extra seqs");
}

#[test]
fn runtime_tiny_rings_match_direct_run_on_shutdown() {
    let commands = CommandGen::generate(SEED, 3_000);
    let expected = reference(&commands);
    let got = run_split(commands, small(1, 1, 1), false);
    assert_exact_sequence(&got, 3_000);
    assert_eq!(got, expected);
}

#[test]
fn runtime_tiny_rings_match_direct_run_on_sender_drop() {
    let commands = CommandGen::generate(SEED ^ 1, 3_000);
    let expected = reference(&commands);
    let got = run_split(commands, small(2, 2, usize::MAX), true);
    assert_exact_sequence(&got, 3_000);
    assert_eq!(got, expected);
}

#[test]
fn runtime_zero_sized_config_is_usable() {
    let commands = CommandGen::generate(SEED ^ 2, 500);
    let expected = reference(&commands);
    let got = run_split(commands, small(0, 0, 0), false);
    assert_eq!(got, expected);
}

#[test]
fn runtime_repeated_start_stop_loses_nothing() {
    for round in 0..50u64 {
        let commands = CommandGen::generate(SEED.wrapping_add(round), 40);
        let expected = reference(&commands);
        let got = run_split(commands, small(4, 2, 3), round % 2 == 0);
        assert_eq!(got, expected, "round {round}");
    }
}

#[test]
fn runtime_immediate_shutdown_and_drop() {
    let (tx, mut rx, engine) = spawn(small(1, 1, 1)).unwrap();
    tx.shutdown();
    let mut n = 0;
    rx.drain_until_stopped(|_| n += 1);
    assert_eq!(n, 0);
    assert_eq!(engine.join().unwrap().engine.last_seq(), 0);

    let (tx, rx, engine) = spawn(small(1, 1, 1)).unwrap();
    drop(rx);
    drop(tx);
    assert_eq!(engine.join().unwrap().engine.last_seq(), 0);
}

#[test]
fn runtime_receiver_dropped_mid_stream_engine_finishes() {
    let commands = CommandGen::generate(SEED ^ 3, 2_000);
    let (mut tx, mut rx, engine) = spawn(small(4, 2, 2)).unwrap();
    let reader = thread::spawn(move || {
        let mut got = 0;
        while got < 100 {
            got += rx.recv_batch(8, |_| {});
        }
        drop(rx);
    });
    for cmd in commands {
        tx.send(cmd).expect("engine alive");
    }
    tx.shutdown();
    reader.join().unwrap();
    assert_eq!(engine.join().unwrap().engine.last_seq(), 2_000);
}

#[test]
fn codec_round_trips_every_generated_command() {
    let commands = CommandGen::generate(SEED ^ 4, 20_000);
    let mut buf = Vec::new();
    for cmd in &commands {
        buf.clear();
        encode_command(cmd, &mut buf);
        let (back, len) = decode_command(&buf).unwrap();
        assert_eq!(back, *cmd);
        assert_eq!(len, buf.len());
    }
}

#[test]
fn codec_every_truncation_is_an_error_not_a_panic() {
    let commands = CommandGen::generate(SEED ^ 5, 64);
    let mut bytes = Vec::new();
    write_log(&mut bytes, &commands).unwrap();
    for cut in 0..bytes.len() {
        assert!(
            read_log(&bytes[..cut]).is_err(),
            "prefix of {cut} bytes accepted"
        );
    }
    assert_eq!(read_log(bytes.as_slice()).unwrap(), commands);
}

#[test]
fn codec_trailing_bytes_and_count_mismatch_are_rejected() {
    let commands = CommandGen::generate(SEED ^ 6, 8);
    let mut bytes = Vec::new();
    write_log(&mut bytes, &commands).unwrap();
    let mut longer = bytes.clone();
    longer.push(0xff);
    assert!(read_log(longer.as_slice()).is_err());
    let mut wrong_count = bytes.clone();
    wrong_count[8..16].copy_from_slice(&7u64.to_le_bytes());
    assert!(read_log(wrong_count.as_slice()).is_err());
}

#[test]
fn codec_huge_header_count_does_not_allocate_or_panic() {
    for count in [u64::MAX, u64::MAX / 2, 1 << 40, 1 << 32] {
        let mut bytes = LOG_MAGIC.to_vec();
        bytes.extend_from_slice(&count.to_le_bytes());
        // One valid cancel so the body is non-empty.
        encode_command(
            &Command::Cancel {
                id: engine::OrderId(1),
            },
            &mut bytes,
        );
        assert!(read_log(bytes.as_slice()).is_err());
    }
}

#[test]
fn codec_random_bytes_never_panic() {
    let mut rng = engine::replay::SplitMix64::new(SEED ^ 7);
    let mut buf = Vec::new();
    for _ in 0..20_000 {
        buf.clear();
        let len = rng.below(40) as usize;
        for _ in 0..len {
            buf.push(rng.next_u64() as u8);
        }
        if let Ok((_, used)) = decode_command(&buf) {
            assert!(used <= buf.len());
        }
        let mut log = LOG_MAGIC.to_vec();
        log.extend_from_slice(&(rng.below(4)).to_le_bytes());
        log.extend_from_slice(&buf);
        let _ = read_log(log.as_slice());
    }
}
