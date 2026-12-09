//! Idle strategy of the engine thread: a parked engine is always woken by a
//! push, a shutdown or the sender going away (no lost wake-ups), busy-spin
//! never parks, and ring occupancy is observable on both ends.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use engine::{
    spawn, AccountId, Command, CommandSender, EngineConfig, EngineExit, EngineThread,
    EventReceiver, IdleStrategy, OrderId, OrderKind, Price, Qty, SeqEvent, Side, StpMode,
};

/// Long enough to only ever trip on a lost wake-up, never on a slow machine.
const DEADLINE: Duration = Duration::from_secs(10);

fn park_eagerly() -> EngineConfig {
    EngineConfig {
        inbound_capacity: 8,
        outbound_capacity: 64,
        idle: IdleStrategy::SpinThenPark { spin_iters: 0 },
        ..EngineConfig::default()
    }
}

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

/// Reads events until one with `seq` arrives; panics after [`DEADLINE`].
fn wait_for(rx: &mut EventReceiver, seq: u64) -> Vec<SeqEvent> {
    let start = Instant::now();
    let mut got = Vec::new();
    loop {
        rx.recv_batch(usize::MAX, |e| got.push(e));
        if got.last().is_some_and(|e| e.seq >= seq) {
            return got;
        }
        assert!(
            start.elapsed() < DEADLINE,
            "no answer for seq {seq}: lost wake-up"
        );
        thread::yield_now();
    }
}

/// Joins the engine thread, failing instead of hanging if it never stops.
fn join_within(engine: EngineThread, rx: EventReceiver) -> EngineExit {
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut rx = rx;
        rx.drain_until_stopped(|_| {});
        done_tx.send(engine.join().expect("engine panicked")).ok();
    });
    done_rx
        .recv_timeout(DEADLINE)
        .expect("engine did not stop: lost wake-up")
}

#[test]
fn parked_engine_answers_every_command() {
    let (mut tx, mut rx, engine) = spawn(park_eagerly()).unwrap();
    let rounds = if cfg!(debug_assertions) {
        5_000
    } else {
        50_000
    };
    for i in 1..=rounds {
        let side = if i % 2 == 0 { Side::Buy } else { Side::Sell };
        tx.send(limit(i, side, 100 + (i % 7) as i64)).unwrap();
        wait_for(&mut rx, i);
        // Vary the gap so sends land before, during and after the engine
        // announces that it is going to sleep.
        match i % 64 {
            0 => thread::sleep(Duration::from_micros(200)),
            1..=8 => {
                for _ in 0..(i % 9) * 50 {
                    std::hint::spin_loop();
                }
            }
            _ => {}
        }
    }
    tx.shutdown();
    let exit = join_within(engine, rx);
    assert_eq!(exit.engine.last_seq(), rounds);
    assert!(exit.parks > 0, "the engine should have parked");
}

#[test]
fn dropping_the_sender_wakes_a_parked_engine() {
    let (mut tx, mut rx, engine) = spawn(park_eagerly()).unwrap();
    tx.send(limit(1, Side::Buy, 100)).unwrap();
    wait_for(&mut rx, 1);
    thread::sleep(Duration::from_millis(20));
    drop(tx);
    let exit = join_within(engine, rx);
    assert_eq!(exit.engine.last_seq(), 1);
    assert!(exit.parks > 0);
}

#[test]
fn shutdown_wakes_a_parked_engine() {
    let (tx, rx, engine) = spawn(park_eagerly()).unwrap();
    thread::sleep(Duration::from_millis(20));
    tx.shutdown();
    let exit = join_within(engine, rx);
    assert!(exit.parks > 0);
}

#[test]
fn busy_spin_never_parks() {
    let config = EngineConfig {
        idle: IdleStrategy::BusySpin,
        ..EngineConfig::default()
    };
    let (mut tx, mut rx, engine) = spawn(config).unwrap();
    tx.send(limit(1, Side::Buy, 100)).unwrap();
    wait_for(&mut rx, 1);
    thread::sleep(Duration::from_millis(20));
    tx.send(limit(2, Side::Buy, 101)).unwrap();
    wait_for(&mut rx, 2);
    drop(tx);
    let exit = join_within(engine, rx);
    assert_eq!(exit.parks, 0);
}

#[test]
fn ring_occupancy_is_visible_on_both_ends() {
    let (mut tx, mut rx, engine) = spawn(EngineConfig::default()).unwrap();
    assert_eq!(tx.queued(), 0);
    assert_eq!(rx.queued(), 0);
    for i in 1..=10 {
        tx.send(limit(i, Side::Buy, 100)).unwrap();
    }
    // Each resting limit yields Accepted + BookDelta.
    let start = Instant::now();
    while rx.queued() < 20 {
        assert!(start.elapsed() < DEADLINE, "events never arrived");
        thread::yield_now();
    }
    // The engine frees inbound slots once per batch, after publishing the
    // batch's events, so inbound occupancy drops to zero a moment later.
    while tx.queued() > 0 {
        assert!(start.elapsed() < DEADLINE, "inbound ring never drained");
        thread::yield_now();
    }
    let mut n = 0;
    rx.recv_batch(usize::MAX, |_| n += 1);
    assert_eq!(n, 20);
    assert_eq!(rx.queued(), 0);
    drop::<CommandSender>(tx);
    join_within(engine, rx);
}
