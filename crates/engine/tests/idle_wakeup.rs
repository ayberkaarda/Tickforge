//! Wake-up protocol of a parking engine, driven from a separate producer
//! thread: `try_send` pushes, shutdown and sender drop must each reach an
//! engine that is parked or just about to park.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use engine::{
    spawn, AccountId, Command, CommandSender, EngineConfig, EngineExit, EngineThread,
    EventReceiver, IdleStrategy, OrderId, OrderKind, Price, Qty, SendError, Side, StpMode,
};

const DEADLINE: Duration = Duration::from_secs(10);

fn config(spin_iters: u32) -> EngineConfig {
    EngineConfig {
        inbound_capacity: 4,
        outbound_capacity: 64,
        idle: IdleStrategy::SpinThenPark { spin_iters },
        ..EngineConfig::default()
    }
}

fn limit(id: u64) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side: if id.is_multiple_of(2) {
            Side::Buy
        } else {
            Side::Sell
        },
        kind: OrderKind::Limit {
            price: Price(100 + (id % 5) as i64),
        },
        qty: Qty(1),
        account: AccountId(0),
        stp: StpMode::None,
    }
}

fn try_send_until_queued(tx: &mut CommandSender, cmd: Command) {
    let mut cmd = cmd;
    let start = Instant::now();
    loop {
        match tx.try_send(cmd) {
            Ok(()) => return,
            Err(SendError::Full(back)) => cmd = back,
            Err(SendError::Stopped(_)) => panic!("engine stopped early"),
        }
        assert!(start.elapsed() < DEADLINE, "inbound ring never drained");
        thread::yield_now();
    }
}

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

/// Cheap xorshift so the gaps are irregular but reproducible.
fn gap(state: &mut u64) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    (*state % 2_048) as u32
}

#[test]
fn try_send_from_another_thread_always_wakes_the_engine() {
    let (tx, mut rx, engine) = spawn(config(0)).unwrap();
    let rounds: u64 = if cfg!(debug_assertions) {
        4_000
    } else {
        40_000
    };
    let (ack_tx, ack_rx) = mpsc::channel::<u64>();
    let producer = thread::spawn(move || {
        let mut tx = tx;
        let mut rng = 0x2545_F491_4F6C_DD1D_u64;
        for i in 1..=rounds {
            try_send_until_queued(&mut tx, limit(i));
            // Wait for the consumer to see the answer, then pause a varying
            // amount so the next push lands at any point of the park sequence.
            ack_rx
                .recv_timeout(DEADLINE)
                .expect("no answer in time: lost wake-up");
            for _ in 0..gap(&mut rng) {
                std::hint::spin_loop();
            }
        }
        tx
    });
    let mut last = 0;
    let start = Instant::now();
    while last < rounds {
        let mut newest = None;
        rx.recv_batch(usize::MAX, |e| newest = Some(e.seq));
        if let Some(seq) = newest {
            if seq > last {
                last = seq;
                ack_tx.send(seq).unwrap();
            }
        } else {
            thread::yield_now();
        }
        assert!(
            start.elapsed() < DEADLINE * 6,
            "stalled at seq {last}: lost wake-up"
        );
    }
    let tx = producer.join().unwrap();
    tx.shutdown();
    let exit = join_within(engine, rx);
    assert!(exit.parks > 0, "the engine never parked");
}

#[test]
fn shutdown_reaches_an_engine_that_is_parked_or_parking() {
    for round in 0..200u32 {
        let (tx, rx, engine) = spawn(config(round % 4)).unwrap();
        // Varying delay: sometimes before the engine parks, sometimes after.
        if round % 2 == 0 {
            thread::sleep(Duration::from_micros(u64::from(round % 7) * 100));
        }
        let shutter = thread::spawn(move || tx.shutdown());
        shutter.join().unwrap();
        join_within(engine, rx);
    }
}

#[test]
fn dropping_the_sender_on_another_thread_stops_a_parked_engine() {
    for round in 0..200u32 {
        let (mut tx, rx, engine) = spawn(config(round % 4)).unwrap();
        tx.send(limit(1)).unwrap();
        if round % 3 == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        thread::spawn(move || drop(tx)).join().unwrap();
        join_within(engine, rx);
    }
}
