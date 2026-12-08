//! Bounded single-producer single-consumer (SPSC) ring buffer.
//!
//! This is the hand-off between the gateway and the engine thread, in the spirit
//! of the LMAX Disruptor: one writer, one reader, no locks, no allocation after
//! construction.
//!
//! Design:
//! - The slot array is allocated once, with a power-of-two capacity, so an index
//!   maps to a slot with a mask instead of a modulo.
//! - `head` (next slot to read) and `tail` (next slot to write) are free-running
//!   `usize` counters that only ever increase (wrapping); `tail - head` is the
//!   number of filled slots. Each lives on its own cache line so the producer and
//!   the consumer never false-share.
//! - Each side owns one counter and only reads the other. Publishing uses
//!   `Release` and observing uses `Acquire`, so a slot's contents are visible
//!   before the index that exposes it.
//! - Each side keeps a cached copy of the other side's counter and only reloads
//!   it (one cross-core cache miss) when the cached value says the ring looks
//!   full or empty.
//!
//! ```
//! let (mut tx, mut rx) = tickforge_ring::channel::<u32>(4);
//! tx.try_push(7).unwrap();
//! assert_eq!(rx.try_pop(), Some(7));
//! assert_eq!(rx.try_pop(), None);
//! ```

use std::cell::UnsafeCell;
use std::fmt;
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

/// Rounds a requested capacity up to the next power of two, the shape the
/// ring requires so that index wrapping is a mask instead of a modulo.
#[must_use]
pub const fn ring_capacity(requested: usize) -> usize {
    if requested <= 1 {
        1
    } else {
        requested.next_power_of_two()
    }
}

/// Largest capacity [`channel`] accepts: 2^30 slots, far beyond any sane
/// hand-off queue and small enough that building the slot array stays bounded.
pub const MAX_CAPACITY: usize = 1 << 30;

/// Pads and aligns a value to 128 bytes: two 64-byte lines, because adjacent-line
/// prefetchers on modern x86 pull cache lines in pairs.
#[derive(Default)]
#[repr(align(128))]
pub struct CachePadded<T>(pub T);

impl<T> Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: fmt::Debug> fmt::Debug for CachePadded<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// State shared by the two handles.
struct Shared<T> {
    /// Next index the consumer reads. Written only by the consumer.
    head: CachePadded<AtomicUsize>,
    /// Next index the producer writes. Written only by the producer.
    tail: CachePadded<AtomicUsize>,
    producer_gone: AtomicBool,
    consumer_gone: AtomicBool,
    mask: usize,
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
}

impl<T> Shared<T> {
    fn capacity(&self) -> usize {
        self.mask + 1
    }

    /// Pointer to the slot for a free-running index.
    fn slot(&self, index: usize) -> *mut MaybeUninit<T> {
        self.slots[index & self.mask].get()
    }

    fn len(&self) -> usize {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        // Both handles are gone, so we have exclusive access.
        let head = *self.head.0.get_mut();
        let tail = *self.tail.0.get_mut();
        let mut i = head;
        while i != tail {
            // SAFETY: slots in [head, tail) were written by the producer and not
            // yet read by the consumer, so each holds an initialised value that
            // is dropped exactly once here.
            unsafe { (*self.slot(i)).assume_init_drop() };
            i = i.wrapping_add(1);
        }
    }
}

/// Creates a ring with room for at least `capacity` items (rounded up to a power
/// of two, minimum 1) and returns its two ends.
///
/// # Panics
/// If `capacity` exceeds [`MAX_CAPACITY`]. The bound holds for every `T`,
/// including zero-sized types, whose slot array costs no memory but would still
/// take `capacity` steps to build.
#[must_use]
pub fn channel<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    assert!(
        capacity <= MAX_CAPACITY,
        "ring capacity {capacity} exceeds MAX_CAPACITY ({MAX_CAPACITY})"
    );
    let cap = ring_capacity(capacity);
    let slots = (0..cap)
        .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let shared = Arc::new(Shared {
        head: CachePadded(AtomicUsize::new(0)),
        tail: CachePadded(AtomicUsize::new(0)),
        producer_gone: AtomicBool::new(false),
        consumer_gone: AtomicBool::new(false),
        mask: cap - 1,
        slots,
    });
    (
        Producer {
            shared: Arc::clone(&shared),
            tail: 0,
            cached_head: 0,
        },
        Consumer {
            shared,
            head: 0,
            cached_tail: 0,
        },
    )
}

/// The writing end of a ring. Not `Clone`: there is exactly one producer.
pub struct Producer<T> {
    shared: Arc<Shared<T>>,
    /// Local copy of `shared.tail`; only this handle writes it.
    tail: usize,
    /// Last observed `shared.head`; may lag behind the real value.
    cached_head: usize,
}

// SAFETY: the producer moves `T` values into the ring, from where the consumer
// moves them out on another thread, so `T: Send` is required and sufficient.
// All shared state is accessed through atomics or through slots that the
// head/tail protocol hands to exactly one side at a time.
unsafe impl<T: Send> Send for Producer<T> {}

impl<T> Producer<T> {
    /// Pushes `value`, or hands it back if the ring is full.
    ///
    /// # Errors
    /// Returns `Err(value)` when there is no free slot.
    pub fn try_push(&mut self, value: T) -> Result<(), T> {
        let cap = self.shared.capacity();
        if self.tail.wrapping_sub(self.cached_head) == cap {
            // Looks full: refresh our view of the consumer. Acquire pairs with
            // the consumer's Release store, so its reads of those slots are done.
            self.cached_head = self.shared.head.load(Ordering::Acquire);
            if self.tail.wrapping_sub(self.cached_head) == cap {
                return Err(value);
            }
        }
        // SAFETY: tail - head < capacity, so slot `tail` is not visible to the
        // consumer (it only reads below the published tail) and is either never
        // written or already moved out. We are the only writer.
        unsafe { (*self.shared.slot(self.tail)).write(value) };
        self.tail = self.tail.wrapping_add(1);
        // Release publishes the slot write before the new tail.
        self.shared.tail.store(self.tail, Ordering::Release);
        Ok(())
    }

    /// Number of slots.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.shared.capacity()
    }

    /// Items currently queued (a snapshot; the consumer may be popping).
    #[must_use]
    pub fn len(&self) -> usize {
        self.shared.len()
    }

    /// True when no items are queued (a snapshot).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True once the consumer handle has been dropped; nothing pushed after that
    /// will ever be read.
    #[must_use]
    pub fn is_abandoned(&self) -> bool {
        self.shared.consumer_gone.load(Ordering::Acquire)
    }
}

impl<T> Drop for Producer<T> {
    fn drop(&mut self) {
        self.shared.producer_gone.store(true, Ordering::Release);
    }
}

impl<T> fmt::Debug for Producer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .finish()
    }
}

/// The reading end of a ring. Not `Clone`: there is exactly one consumer.
pub struct Consumer<T> {
    shared: Arc<Shared<T>>,
    /// Local copy of `shared.head`; only this handle writes it.
    head: usize,
    /// Last observed `shared.tail`; may lag behind the real value.
    cached_tail: usize,
}

// SAFETY: see `Producer`; the consumer only takes `T` values out of slots the
// producer has published.
unsafe impl<T: Send> Send for Consumer<T> {}

impl<T> Consumer<T> {
    /// Number of items readable without reloading the producer's tail, after
    /// reloading it if the cached view is empty.
    fn available(&mut self) -> usize {
        if self.cached_tail == self.head {
            // Acquire pairs with the producer's Release store of `tail`, making
            // the slot contents below it visible.
            self.cached_tail = self.shared.tail.load(Ordering::Acquire);
        }
        self.cached_tail.wrapping_sub(self.head)
    }

    /// Pops the oldest item, if any.
    pub fn try_pop(&mut self) -> Option<T> {
        if self.available() == 0 {
            return None;
        }
        // SAFETY: head < published tail, so the producer has initialised this
        // slot and will not touch it until we advance `head` past it.
        let value = unsafe { (*self.shared.slot(self.head)).assume_init_read() };
        self.head = self.head.wrapping_add(1);
        // Release orders our read of the slot before the producer may reuse it.
        self.shared.head.store(self.head, Ordering::Release);
        Some(value)
    }

    /// Pops up to `max` items in FIFO order, passing each to `f`, and returns how
    /// many were popped. The consumer index is published once for the whole
    /// batch, which is cheaper than repeated [`Consumer::try_pop`] calls.
    pub fn pop_batch<F: FnMut(T)>(&mut self, max: usize, mut f: F) -> usize {
        let n = self.available().min(max);
        if n == 0 {
            return 0;
        }

        /// Publishes progress even if `f` panics, so already-moved-out items are
        /// never read (and dropped) a second time.
        struct Commit<'a, T> {
            consumer: &'a mut Consumer<T>,
        }
        impl<T> Drop for Commit<'_, T> {
            fn drop(&mut self) {
                let c = &mut *self.consumer;
                c.shared.head.store(c.head, Ordering::Release);
            }
        }

        let guard = Commit { consumer: self };
        for _ in 0..n {
            let c = &mut *guard.consumer;
            // SAFETY: same argument as `try_pop`: every index below
            // `cached_tail` (which `n` does not exceed) is initialised and
            // owned by the consumer until `head` is published.
            let value = unsafe { (*c.shared.slot(c.head)).assume_init_read() };
            c.head = c.head.wrapping_add(1);
            f(value);
        }
        drop(guard);
        n
    }

    /// Number of slots.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.shared.capacity()
    }

    /// Items currently queued (a snapshot; the producer may be pushing).
    #[must_use]
    pub fn len(&self) -> usize {
        self.shared.len()
    }

    /// True when no items are queued (a snapshot).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True once the producer handle has been dropped. Items it pushed before
    /// that are still readable; check [`Consumer::try_pop`] until it returns
    /// `None` after seeing this flag to drain them.
    #[must_use]
    pub fn is_abandoned(&self) -> bool {
        self.shared.producer_gone.load(Ordering::Acquire)
    }
}

impl<T> Drop for Consumer<T> {
    fn drop(&mut self) {
        self.shared.consumer_gone.store(true, Ordering::Release);
    }
}

impl<T> fmt::Debug for Consumer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Consumer")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use std::thread;

    #[test]
    fn capacity_is_power_of_two() {
        assert_eq!(ring_capacity(0), 1);
        assert_eq!(ring_capacity(1000), 1024);
        assert_eq!(ring_capacity(1024), 1024);
        let (tx, rx) = channel::<u8>(5);
        assert_eq!(tx.capacity(), 8);
        assert_eq!(rx.capacity(), 8);
    }

    #[test]
    #[should_panic(expected = "exceeds MAX_CAPACITY")]
    fn huge_capacity_is_rejected_even_for_zero_sized_items() {
        let _ = channel::<()>(usize::MAX / 2);
    }

    #[test]
    fn max_capacity_is_a_power_of_two() {
        assert!(MAX_CAPACITY.is_power_of_two());
        assert_eq!(ring_capacity(MAX_CAPACITY), MAX_CAPACITY);
    }

    #[test]
    fn padded_counters_sit_on_separate_lines() {
        assert_eq!(std::mem::align_of::<CachePadded<AtomicUsize>>(), 128);
        assert_eq!(std::mem::size_of::<CachePadded<AtomicUsize>>(), 128);
    }

    #[test]
    fn fifo_and_full_and_empty() {
        let (mut tx, mut rx) = channel(4);
        assert!(rx.is_empty());
        for i in 0..4 {
            tx.try_push(i).unwrap();
        }
        assert_eq!(tx.try_push(99), Err(99));
        assert_eq!(rx.len(), 4);
        for i in 0..4 {
            assert_eq!(rx.try_pop(), Some(i));
        }
        assert_eq!(rx.try_pop(), None);
    }

    #[test]
    fn wraps_around_many_times() {
        let (mut tx, mut rx) = channel(8);
        let mut next_in = 0u64;
        let mut next_out = 0u64;
        // Uneven push/pop counts so head and tail land on every slot offset.
        for round in 0..1000 {
            for _ in 0..(round % 7 + 1) {
                if tx.try_push(next_in).is_ok() {
                    next_in += 1;
                }
            }
            for _ in 0..(round % 5 + 1) {
                if let Some(v) = rx.try_pop() {
                    assert_eq!(v, next_out);
                    next_out += 1;
                }
            }
            assert!(tx.len() <= 8);
        }
        while let Some(v) = rx.try_pop() {
            assert_eq!(v, next_out);
            next_out += 1;
        }
        assert_eq!(next_in, next_out);
        assert!(next_in > 8 * 100);
    }

    #[test]
    fn counters_wrap_past_usize_max() {
        let (mut tx, mut rx) = channel(4);
        let start = usize::MAX - 5;
        // Start both sides just below the wrap point of the index counters.
        tx.tail = start;
        tx.cached_head = start;
        tx.shared.tail.store(start, Ordering::Relaxed);
        tx.shared.head.store(start, Ordering::Relaxed);
        rx.head = start;
        rx.cached_tail = start;
        for i in 0..40 {
            tx.try_push(i).unwrap();
            tx.try_push(i + 1000).unwrap();
            assert_eq!(rx.len(), 2);
            assert_eq!(rx.try_pop(), Some(i));
            assert_eq!(rx.try_pop(), Some(i + 1000));
        }
        assert!(rx.head < start, "the head index wrapped");
    }

    #[test]
    fn pop_batch_respects_max_and_order() {
        let (mut tx, mut rx) = channel(16);
        for i in 0..10 {
            tx.try_push(i).unwrap();
        }
        let mut got = Vec::new();
        assert_eq!(rx.pop_batch(4, |v| got.push(v)), 4);
        assert_eq!(rx.pop_batch(100, |v| got.push(v)), 6);
        assert_eq!(rx.pop_batch(100, |v| got.push(v)), 0);
        assert_eq!(got, (0..10).collect::<Vec<_>>());
        // The freed slots are reusable.
        for i in 0..16 {
            tx.try_push(i).unwrap();
        }
    }

    #[test]
    fn unread_items_are_dropped_once() {
        let marker = Rc::new(());
        {
            let (mut tx, mut rx) = channel(8);
            for _ in 0..5 {
                tx.try_push(Rc::clone(&marker)).unwrap();
            }
            drop(rx.try_pop());
            assert_eq!(Rc::strong_count(&marker), 5);
        }
        assert_eq!(Rc::strong_count(&marker), 1);
    }

    #[test]
    fn panic_inside_pop_batch_does_not_double_drop() {
        let marker = Rc::new(());
        let (mut tx, mut rx) = channel(8);
        for _ in 0..6 {
            tx.try_push(Rc::clone(&marker)).unwrap();
        }
        let mut seen = 0;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.pop_batch(6, |v| {
                seen += 1;
                drop(v);
                assert!(seen < 3, "boom");
            });
        }));
        assert!(result.is_err());
        assert_eq!(rx.len(), 3);
        drop((tx, rx));
        assert_eq!(Rc::strong_count(&marker), 1);
    }

    #[test]
    fn abandonment_is_visible_to_the_other_side() {
        let (tx, rx) = channel::<u8>(2);
        assert!(!tx.is_abandoned());
        drop(rx);
        assert!(tx.is_abandoned());
        let (tx, rx) = channel::<u8>(2);
        drop(tx);
        assert!(rx.is_abandoned());
    }

    #[test]
    fn two_thread_stress_preserves_order_and_count() {
        const N: u64 = if cfg!(debug_assertions) {
            2_000_000
        } else {
            20_000_000
        };
        let (mut tx, mut rx) = channel::<u64>(1024);
        let producer = thread::spawn(move || {
            let mut i = 0;
            while i < N {
                match tx.try_push(i) {
                    Ok(()) => i += 1,
                    Err(_) => std::hint::spin_loop(),
                }
            }
        });
        let mut expected = 0u64;
        let mut sum = 0u64;
        while expected < N {
            let popped = rx.pop_batch(256, |v| {
                assert_eq!(v, expected, "out of order");
                expected += 1;
                sum = sum.wrapping_add(v);
            });
            if popped == 0 {
                if let Some(v) = rx.try_pop() {
                    assert_eq!(v, expected, "out of order");
                    expected += 1;
                    sum = sum.wrapping_add(v);
                } else {
                    std::hint::spin_loop();
                }
            }
        }
        producer.join().unwrap();
        assert_eq!(rx.try_pop(), None);
        assert_eq!(sum, N * (N - 1) / 2);
    }

    #[test]
    fn two_thread_stress_with_heap_values() {
        const N: usize = 200_000;
        let (mut tx, mut rx) = channel::<Box<usize>>(64);
        let producer = thread::spawn(move || {
            for i in 0..N {
                let mut v = Box::new(i);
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
        while expected < N {
            match rx.try_pop() {
                Some(v) => {
                    assert_eq!(*v, expected);
                    expected += 1;
                }
                None => thread::yield_now(),
            }
        }
        producer.join().unwrap();
        assert!(rx.is_abandoned());
    }
}
