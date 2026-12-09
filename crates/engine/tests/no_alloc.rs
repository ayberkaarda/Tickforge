//! The dense book does not allocate on the hot path once warmed up.
//!
//! A counting global allocator tallies heap allocations made by the test
//! thread while the seeded replay stream runs through a warmed-up book. The
//! stream stays inside the default dense window, so the dense book must not
//! allocate at all; the baseline book is measured for comparison only.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use engine::replay::CommandGen;
use engine::{BaselineBook, Book, Command, DenseBook, Event};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

fn note_allocation() {
    if COUNTING.with(Cell::get) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: forwards every call unchanged to the system allocator; the counter
// has no effect on the memory handed out.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_allocation();
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const WARMUP: usize = if cfg!(debug_assertions) {
    20_000
} else {
    100_000
};
const MEASURED: usize = if cfg!(debug_assertions) {
    20_000
} else {
    400_000
};

/// Allocations made while `measured` runs through a book warmed up on `warmup`.
fn allocations<B: Book>(mut book: B, warmup: &[Command], measured: &[Command]) -> u64 {
    let mut out: Vec<Event> = Vec::with_capacity(1 << 16);
    for &cmd in warmup {
        out.clear();
        book.process(cmd, &mut out);
    }
    ALLOCATIONS.store(0, Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for &cmd in measured {
        out.clear();
        book.process(cmd, &mut out);
    }
    COUNTING.with(|c| c.set(false));
    std::hint::black_box(&book);
    ALLOCATIONS.load(Ordering::Relaxed)
}

#[test]
fn dense_book_hot_path_does_not_allocate_after_warmup() {
    let commands = CommandGen::generate(0x7f4a_7c15_7469_636b, WARMUP + MEASURED);
    let (warmup, measured) = commands.split_at(WARMUP);

    let dense = DenseBook::new();
    let dense_allocs = allocations(dense, warmup, measured);
    let baseline_allocs = allocations(BaselineBook::new(), warmup, measured);
    println!(
        "allocations over {MEASURED} commands after {WARMUP} warm-up: \
         dense {dense_allocs}, baseline {baseline_allocs}"
    );
    assert_eq!(dense_allocs, 0, "dense book allocated on the hot path");
}

/// Self-trade prevention cancels makers and aggressors through the same slab
/// and index paths as ordinary cancels: still no allocation.
#[test]
fn dense_book_self_trade_path_does_not_allocate_after_warmup() {
    let commands: Vec<Command> = CommandGen::new(0x7f4a_7c15_7469_636b)
        .with_self_trade(4)
        .take(WARMUP + MEASURED)
        .collect();
    let (warmup, measured) = commands.split_at(WARMUP);
    let dense_allocs = allocations(DenseBook::new(), warmup, measured);
    println!(
        "allocations over {MEASURED} self-trade commands after {WARMUP} warm-up: {dense_allocs}"
    );
    assert_eq!(
        dense_allocs, 0,
        "dense book allocated on the self-trade path"
    );
}
