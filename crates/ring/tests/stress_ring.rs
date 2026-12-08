//! Edge-case and cross-thread tests for the SPSC ring: tiny capacities, long
//! wraparound runs, drop accounting of unread items, panics inside a batch, and
//! handles dropped on other threads. Iteration counts shrink under Miri.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use tickforge_ring::{channel, Consumer, Producer};

const fn scaled(native: usize, miri: usize) -> usize {
    if cfg!(miri) {
        miri
    } else {
        native
    }
}

/// A value that counts its drops in a shared counter.
#[derive(Debug)]
struct Tracked {
    value: usize,
    drops: Arc<AtomicUsize>,
}

impl Tracked {
    fn new(value: usize, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            value,
            drops: Arc::clone(drops),
        }
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

fn assert_send<T: Send>() {}

#[test]
fn handles_are_send_for_send_items() {
    assert_send::<Producer<String>>();
    assert_send::<Consumer<String>>();
    assert_send::<Producer<Box<u64>>>();
}

#[test]
fn capacity_one_alternates_push_and_pop() {
    let (mut tx, mut rx) = channel::<Box<usize>>(1);
    assert_eq!(tx.capacity(), 1);
    for i in 0..scaled(10_000, 200) {
        assert!(tx.try_push(Box::new(i)).is_ok());
        let back = tx.try_push(Box::new(usize::MAX)).unwrap_err();
        assert_eq!(*back, usize::MAX);
        assert_eq!(tx.len(), 1);
        assert_eq!(rx.try_pop().map(|b| *b), Some(i));
        assert_eq!(rx.try_pop(), None);
        assert!(rx.is_empty());
    }
}

#[test]
fn capacity_two_batches_across_the_seam() {
    let (mut tx, mut rx) = channel::<usize>(2);
    assert_eq!(tx.capacity(), 2);
    let mut next_in = 0;
    let mut next_out = 0;
    for round in 0..scaled(10_000, 300) {
        for _ in 0..(round % 3) {
            if tx.try_push(next_in).is_ok() {
                next_in += 1;
            }
        }
        let max = round % 4;
        let n = rx.pop_batch(max, |v| {
            assert_eq!(v, next_out);
            next_out += 1;
        });
        assert!(n <= max);
        assert!(tx.len() <= 2);
    }
    while let Some(v) = rx.try_pop() {
        assert_eq!(v, next_out);
        next_out += 1;
    }
    assert_eq!(next_in, next_out);
}

#[test]
fn pop_batch_with_zero_max_takes_nothing() {
    let (mut tx, mut rx) = channel::<u8>(4);
    tx.try_push(1).unwrap();
    assert_eq!(rx.pop_batch(0, |_| panic!("called")), 0);
    assert_eq!(rx.try_pop(), Some(1));
}

#[test]
fn every_value_is_dropped_exactly_once_after_wraparound() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut pushed = 0;
    {
        let (mut tx, mut rx) = channel::<Tracked>(4);
        // Advance head/tail past several wraps, leaving items in flight that
        // straddle the slot-array seam.
        for _ in 0..scaled(1_003, 23) {
            tx.try_push(Tracked::new(pushed, &drops)).unwrap();
            pushed += 1;
            drop(rx.try_pop().unwrap());
        }
        for _ in 0..3 {
            tx.try_push(Tracked::new(pushed, &drops)).unwrap();
            pushed += 1;
        }
        assert_eq!(drops.load(Ordering::Relaxed), pushed - 3);
    }
    assert_eq!(drops.load(Ordering::Relaxed), pushed);
}

#[test]
fn full_ring_dropped_without_reading_releases_all_items() {
    let drops = Arc::new(AtomicUsize::new(0));
    let (mut tx, rx) = channel::<Tracked>(8);
    for i in 0..8 {
        tx.try_push(Tracked::new(i, &drops)).unwrap();
    }
    let rejected = tx.try_push(Tracked::new(99, &drops)).unwrap_err();
    assert_eq!(rejected.value, 99);
    drop(rejected);
    drop(rx);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    drop(tx);
    assert_eq!(drops.load(Ordering::Relaxed), 9);
}

#[test]
fn panic_mid_batch_keeps_remaining_items_in_order() {
    let drops = Arc::new(AtomicUsize::new(0));
    let (mut tx, mut rx) = channel::<Tracked>(8);
    for i in 0..8 {
        tx.try_push(Tracked::new(i, &drops)).unwrap();
    }
    let mut seen = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        rx.pop_batch(8, |v| {
            seen.push(v.value);
            assert!(v.value < 4, "stop");
        });
    }));
    assert!(result.is_err());
    assert_eq!(seen, vec![0, 1, 2, 3, 4]);
    // The item that was being handled when the panic hit was dropped by the
    // unwinding closure; nothing was dropped twice.
    assert_eq!(drops.load(Ordering::Relaxed), 5);
    assert_eq!(rx.len(), 3);
    // The freed slots are usable again and order continues.
    for i in 8..13 {
        tx.try_push(Tracked::new(i, &drops)).unwrap();
    }
    assert!(tx.try_push(Tracked::new(100, &drops)).is_err());
    let mut rest = Vec::new();
    while let Some(v) = rx.try_pop() {
        rest.push(v.value);
    }
    assert_eq!(rest, (5..13).collect::<Vec<_>>());
    drop((tx, rx));
    assert_eq!(drops.load(Ordering::Relaxed), 14);
}

#[test]
fn consumer_dropped_on_another_thread_frees_items() {
    let drops = Arc::new(AtomicUsize::new(0));
    let (mut tx, rx) = channel::<Tracked>(4);
    for i in 0..3 {
        tx.try_push(Tracked::new(i, &drops)).unwrap();
    }
    thread::spawn(move || drop(rx)).join().unwrap();
    assert!(tx.is_abandoned());
    assert_eq!(drops.load(Ordering::Relaxed), 0);
    drop(tx);
    assert_eq!(drops.load(Ordering::Relaxed), 3);
}

/// Producer pushes `n` heap values through a ring of `cap`, then drops its
/// handle; the consumer drains until abandoned and empty.
fn threaded_round_trip(cap: usize, n: usize, batch: usize) {
    let drops = Arc::new(AtomicUsize::new(0));
    let (mut tx, mut rx) = channel::<Tracked>(cap);
    let producer_drops = Arc::clone(&drops);
    let producer = thread::spawn(move || {
        for i in 0..n {
            let mut v = Tracked::new(i, &producer_drops);
            loop {
                match tx.try_push(v) {
                    Ok(()) => break,
                    Err(back) => {
                        v = back;
                        thread::yield_now();
                    }
                }
            }
        }
    });
    let mut expected = 0;
    loop {
        let got = rx.pop_batch(batch, |v| {
            assert_eq!(v.value, expected, "out of order");
            expected += 1;
        });
        if got == 0 {
            if rx.is_abandoned() && rx.is_empty() {
                break;
            }
            thread::yield_now();
        }
    }
    producer.join().unwrap();
    assert_eq!(expected, n);
    assert_eq!(drops.load(Ordering::Relaxed), n);
}

#[test]
fn threaded_capacity_one() {
    threaded_round_trip(1, scaled(50_000, 60), 4);
}

#[test]
fn threaded_capacity_two() {
    threaded_round_trip(2, scaled(50_000, 60), 1);
}

#[test]
fn threaded_larger_ring_large_batches() {
    threaded_round_trip(16, scaled(200_000, 120), usize::MAX);
}

#[test]
fn consumer_dropped_while_producer_is_pushing() {
    let drops = Arc::new(AtomicUsize::new(0));
    let (mut tx, mut rx) = channel::<Tracked>(4);
    let producer_drops = Arc::clone(&drops);
    let total = scaled(20_000, 50);
    let producer = thread::spawn(move || {
        let mut pushed = 0;
        let mut created = 0;
        while pushed < total {
            if tx.is_abandoned() {
                break;
            }
            created += 1;
            if tx.try_push(Tracked::new(pushed, &producer_drops)).is_ok() {
                pushed += 1;
            } else {
                thread::yield_now();
            }
        }
        created
    });
    let mut read = 0;
    while read < total / 2 {
        if rx.try_pop().is_some() {
            read += 1;
        } else {
            thread::yield_now();
        }
    }
    drop(rx);
    let created = producer.join().unwrap();
    assert_eq!(drops.load(Ordering::Relaxed), created);
}
