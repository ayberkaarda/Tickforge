//! Engine runtime: sequencer plus the matching loop on its own thread.
//!
//! ```text
//! CommandSender --[inbound SPSC ring]--> engine thread --[outbound SPSC ring]--> EventReceiver
//!                                         Sequencer -> Book::process
//! ```
//!
//! The engine thread is the single writer of the book. Every command it takes
//! off the inbound ring gets the next engine sequence number (1, 2, 3, ...), and
//! every event that command produces is published tagged with that number, so a
//! downstream reader can detect gaps. Each command produces at least one event,
//! so the outbound stream carries every sequence number.

use std::any::Any;
use std::hint;
use std::io;
use std::sync::atomic::{fence, AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle, Thread};

use serde::{Deserialize, Serialize};
use tickforge_ring::{channel, Consumer, Producer};

use crate::book::{Book, Limits, OrderBook};
use crate::messages::{Command, Event};

/// An outbound event tagged with the sequence number of the command that caused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SeqEvent {
    pub seq: u64,
    pub event: Event,
}

/// Assigns strictly increasing engine sequence numbers, starting at 1.
#[derive(Debug, Clone, Default)]
pub struct Sequencer {
    last: u64,
}

impl Sequencer {
    /// A sequencer whose first number will be 1.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: 0 }
    }

    /// A sequencer that continues after `last` (e.g. after a restart).
    #[must_use]
    pub const fn resume_after(last: u64) -> Self {
        Self { last }
    }

    /// Takes the next sequence number.
    ///
    /// # Panics
    /// After `u64::MAX` numbers, which is unreachable in practice.
    pub fn next_seq(&mut self) -> u64 {
        self.last = self.last.checked_add(1).expect("sequence number overflow");
        self.last
    }

    /// The most recently assigned number, 0 if none yet.
    #[must_use]
    pub const fn last(&self) -> u64 {
        self.last
    }
}

/// Sequencer + book + a reusable event buffer: everything the engine thread owns.
///
/// Generic over the [`Book`] implementation; defaults to [`OrderBook`]. Usable
/// synchronously too, which is how the runtime is tested without threads.
#[derive(Debug)]
pub struct Engine<B = OrderBook> {
    book: B,
    sequencer: Sequencer,
    scratch: Vec<Event>,
}

impl<B: Book> Engine<B> {
    /// Initial capacity of the reusable event buffer. A command that sweeps more
    /// levels than this grows it once; after that the hot path does not allocate
    /// for events.
    const SCRATCH_CAPACITY: usize = 256;

    /// An engine over an existing book, numbering from 1.
    #[must_use]
    pub fn new(book: B) -> Self {
        Self {
            book,
            sequencer: Sequencer::new(),
            scratch: Vec::with_capacity(Self::SCRATCH_CAPACITY),
        }
    }

    /// An engine over a recovered book whose last applied command had
    /// sequence number `last_seq`; the next command gets `last_seq + 1`.
    #[must_use]
    pub fn resume(book: B, last_seq: u64) -> Self {
        Self {
            book,
            sequencer: Sequencer::resume_after(last_seq),
            scratch: Vec::with_capacity(Self::SCRATCH_CAPACITY),
        }
    }

    /// Sequences `cmd`, applies it to the book and passes every resulting event,
    /// tagged with the new sequence number, to `emit`. Returns that number.
    pub fn handle<F: FnMut(SeqEvent)>(&mut self, cmd: Command, mut emit: F) -> u64 {
        let seq = self.sequencer.next_seq();
        self.scratch.clear();
        self.book.process(cmd, &mut self.scratch);
        for &event in &self.scratch {
            emit(SeqEvent { seq, event });
        }
        seq
    }

    /// The book as of the last handled command.
    #[must_use]
    pub fn book(&self) -> &B {
        &self.book
    }

    /// Sequence number of the last handled command, 0 if none.
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.sequencer.last()
    }

    /// Consumes the engine, returning its book.
    #[must_use]
    pub fn into_book(self) -> B {
        self.book
    }
}

/// Spin-then-yield backoff for the busy loops on both ends of the rings.
///
/// Never sleeps: an engine thread trades a core for latency.
#[derive(Debug, Default)]
pub struct Backoff {
    step: u32,
}

impl Backoff {
    const SPIN_LIMIT: u32 = 6;
    const YIELD_LIMIT: u32 = 10;

    /// A fresh backoff, starting with the shortest spin.
    #[must_use]
    pub const fn new() -> Self {
        Self { step: 0 }
    }

    /// Back to the shortest spin; call after useful work.
    pub fn reset(&mut self) {
        self.step = 0;
    }

    /// Waits a little: exponentially growing CPU spin hints, then `yield_now`.
    pub fn snooze(&mut self) {
        if self.step <= Self::SPIN_LIMIT {
            for _ in 0..(1u32 << self.step) {
                hint::spin_loop();
            }
        } else {
            thread::yield_now();
        }
        if self.step <= Self::YIELD_LIMIT {
            self.step += 1;
        }
    }
}

/// Settings for [`spawn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// Inbound ring slots (rounded up to a power of two).
    pub inbound_capacity: usize,
    /// Outbound ring slots (rounded up to a power of two).
    pub outbound_capacity: usize,
    /// Most commands taken off the inbound ring per batch.
    pub batch: usize,
    /// Core to pin the engine thread to. Only honoured with the `affinity`
    /// feature; otherwise, or if pinning fails, the thread runs unpinned.
    pub pin_core: Option<usize>,
    /// Input limits of the book.
    pub limits: Limits,
    /// What the engine thread does when the inbound ring is empty.
    pub idle: IdleStrategy,
}

/// What the engine thread does while it has no commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleStrategy {
    /// Spin with exponential backoff, then `yield_now`, forever. Lowest wake-up
    /// latency, but burns a core, and on a shared or oversubscribed host the
    /// thread loses its CPU to the scheduler at random, which shows up as
    /// millisecond tails. Best for dedicated cores and throughput benchmarks.
    BusySpin,
    /// Spin and yield like [`IdleStrategy::BusySpin`] for `spin_iters` empty
    /// polls, then park the thread until a sender pushes a command (or goes
    /// away). Costs a wake-up (a few to tens of microseconds) after an idle
    /// spell, but frees the CPU instead of fighting for it.
    SpinThenPark {
        /// Empty polls of the inbound ring before parking.
        spin_iters: u32,
    },
}

impl Default for IdleStrategy {
    fn default() -> Self {
        IdleStrategy::SpinThenPark { spin_iters: 1_024 }
    }
}

/// Lets senders wake a parked engine thread without losing a wake-up.
///
/// Protocol (Dekker style, both sides `SeqCst`): the engine sets `sleeping`,
/// issues a fence, and re-checks the inbound ring (and the sender-gone flag)
/// before parking; a sender publishes its push (or its drop), issues a fence,
/// and then reads `sleeping`. One of the two always sees the other's write, so
/// either the engine finds the command and does not park, or the sender sees
/// `sleeping` and unparks it. `unpark` before `park` is remembered by the
/// thread's token, so that ordering is safe too.
#[derive(Debug, Default)]
struct WakeState {
    sleeping: AtomicBool,
    thread: OnceLock<Thread>,
}

impl WakeState {
    /// Called by a sender after it published a push or dropped its ring end.
    fn notify(&self) {
        fence(Ordering::SeqCst);
        if self.sleeping.load(Ordering::Relaxed) && self.sleeping.swap(false, Ordering::AcqRel) {
            if let Some(thread) = self.thread.get() {
                thread.unpark();
            }
        }
    }
}

/// The sender's handle on [`WakeState`]. Declared after the ring producer in
/// [`CommandSender`], so on drop the producer-gone flag is published first and
/// this then wakes the engine to see it.
#[derive(Debug, Default)]
struct Waker(Arc<WakeState>);

impl Drop for Waker {
    fn drop(&mut self) {
        self.0.notify();
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            inbound_capacity: 1 << 16,
            outbound_capacity: 1 << 18,
            batch: 256,
            pin_core: None,
            limits: Limits::default(),
            idle: IdleStrategy::default(),
        }
    }
}

/// Sees every command the engine thread takes, with its sequence number,
/// just before the command is applied: the hook for an input journal.
///
/// `record` runs on the engine thread, in sequence order, once per command;
/// it must be cheap (a ring push), since it adds to every command's latency.
/// `batch_end` runs after each batch taken off the inbound ring, e.g. to wake
/// a journal writer once per batch rather than per command.
pub trait CommandTap: Send + 'static {
    /// Command `seq` is about to be applied.
    fn record(&mut self, seq: u64, cmd: &Command);

    /// The engine finished a batch of at least one command.
    fn batch_end(&mut self) {}
}

/// The tap that does nothing: the default engine has no journal.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTap;

impl CommandTap for NoTap {
    #[inline(always)]
    fn record(&mut self, _seq: u64, _cmd: &Command) {}
}

/// What travels on the inbound ring.
#[derive(Debug, Clone, Copy)]
enum Inbound {
    Command(Command),
    Shutdown,
}

/// Starts the engine with the default book ([`OrderBook`]) on a dedicated
/// thread named `tickforge-engine`.
///
/// # Errors
/// If the OS refuses to create the thread.
pub fn spawn(config: EngineConfig) -> io::Result<(CommandSender, EventReceiver, EngineThread)> {
    spawn_with::<OrderBook>(config)
}

/// Like [`spawn`], with an explicit book implementation, e.g.
/// `spawn_with::<BaselineBook>(config)`.
///
/// # Errors
/// If the OS refuses to create the thread.
///
/// [`BaselineBook`]: crate::book::BaselineBook
pub fn spawn_with<B: Book + Send + 'static>(
    config: EngineConfig,
) -> io::Result<(CommandSender, EventReceiver, EngineThread<B>)> {
    spawn_engine(config, Engine::new(B::with_limits(config.limits)), NoTap)
}

/// Starts an existing engine (e.g. one recovered from a journal, see
/// [`Engine::resume`]) on the engine thread, passing every command to `tap`
/// before it is applied. `config.limits` is ignored: the book keeps its own.
///
/// # Errors
/// If the OS refuses to create the thread.
pub fn spawn_engine<B: Book + Send + 'static, T: CommandTap>(
    config: EngineConfig,
    engine: Engine<B>,
    tap: T,
) -> io::Result<(CommandSender, EventReceiver, EngineThread<B>)> {
    let (cmd_tx, cmd_rx) = channel::<Inbound>(config.inbound_capacity);
    let (evt_tx, evt_rx) = channel::<SeqEvent>(config.outbound_capacity);
    let batch = config.batch.max(1);
    let pin_core = config.pin_core;
    let idle = config.idle;
    let wake = Arc::new(WakeState::default());
    let engine_wake = Arc::clone(&wake);

    let handle = thread::Builder::new()
        .name("tickforge-engine".into())
        .spawn(move || {
            let pinned = pin_current_thread(pin_core);
            engine_wake
                .thread
                .set(thread::current())
                .expect("engine thread registers once");
            let mut parks = 0;
            let engine = run_loop(
                engine,
                tap,
                cmd_rx,
                evt_tx,
                LoopSettings { batch, idle },
                &engine_wake,
                &mut parks,
            );
            EngineExit {
                engine,
                pinned,
                parks,
            }
        })?;

    Ok((
        CommandSender {
            tx: cmd_tx,
            waker: Waker(wake),
        },
        EventReceiver { rx: evt_rx },
        EngineThread { handle },
    ))
}

#[cfg(feature = "affinity")]
fn pin_current_thread(core: Option<usize>) -> bool {
    core.is_some_and(|id| core_affinity::set_for_current(core_affinity::CoreId { id }))
}

#[cfg(not(feature = "affinity"))]
fn pin_current_thread(_core: Option<usize>) -> bool {
    false
}

#[derive(Debug, Clone, Copy)]
struct LoopSettings {
    batch: usize,
    idle: IdleStrategy,
}

/// The engine thread body. Exits on [`Inbound::Shutdown`] or when the sender is
/// dropped and the inbound ring has been drained.
fn run_loop<B: Book, T: CommandTap>(
    mut engine: Engine<B>,
    mut tap: T,
    mut inbound: Consumer<Inbound>,
    mut outbound: Producer<SeqEvent>,
    settings: LoopSettings,
    wake: &WakeState,
    parks: &mut u64,
) -> Engine<B> {
    let LoopSettings {
        batch,
        idle: strategy,
    } = settings;
    let mut idle = Backoff::new();
    let mut empty_polls = 0u32;
    let mut running = true;
    while running {
        let popped = inbound.pop_batch(batch, |msg| match msg {
            Inbound::Command(cmd) => {
                tap.record(engine.last_seq() + 1, &cmd);
                engine.handle(cmd, |event| publish(&mut outbound, event));
            }
            Inbound::Shutdown => running = false,
        });
        if popped > 0 {
            tap.batch_end();
            idle.reset();
            empty_polls = 0;
        } else if inbound.is_abandoned() {
            // The abandoned flag is read with Acquire after the sender's last
            // push, so an empty ring here really is the end of the input.
            if inbound.is_empty() {
                break;
            }
        } else {
            match strategy {
                IdleStrategy::SpinThenPark { spin_iters } if empty_polls >= spin_iters => {
                    park_until_work(&inbound, wake);
                    *parks += 1;
                    idle.reset();
                    empty_polls = 0;
                }
                _ => {
                    idle.snooze();
                    empty_polls = empty_polls.saturating_add(1);
                }
            }
        }
    }
    engine
}

/// Parks the engine thread unless a command or the sender's departure is
/// already visible after announcing the sleep (see [`WakeState`]).
fn park_until_work(inbound: &Consumer<Inbound>, wake: &WakeState) {
    wake.sleeping.store(true, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    // Spurious wake-ups are harmless: the caller just polls again.
    if inbound.is_empty() && !inbound.is_abandoned() {
        thread::park();
    }
    wake.sleeping.store(false, Ordering::Relaxed);
}

/// Pushes one event, waiting while the outbound ring is full. Events are
/// discarded once the receiver is gone, so a dropped reader cannot wedge the
/// engine.
fn publish(out: &mut Producer<SeqEvent>, mut event: SeqEvent) {
    let mut backoff = Backoff::new();
    loop {
        match out.try_push(event) {
            Ok(()) => return,
            Err(back) => {
                if out.is_abandoned() {
                    return;
                }
                event = back;
                backoff.snooze();
            }
        }
    }
}

/// Why [`CommandSender::try_send`] or [`CommandSender::send`] refused a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The inbound ring is full; retry after the engine catches up.
    Full(Command),
    /// The engine thread has exited (shut down or panicked); it will never run.
    Stopped(Command),
}

impl SendError {
    /// The refused command.
    #[must_use]
    pub const fn into_inner(self) -> Command {
        match self {
            SendError::Full(cmd) | SendError::Stopped(cmd) => cmd,
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SendError::Full(_) => "engine inbound ring is full",
            SendError::Stopped(_) => "engine thread has stopped",
        })
    }
}

impl std::error::Error for SendError {}

/// Writing end of the engine's inbound ring.
///
/// Dropping it also stops the engine, once the commands already queued are processed.
#[derive(Debug)]
pub struct CommandSender {
    // Field order matters: `tx` must drop (publishing "producer gone") before
    // `waker` wakes a parked engine to notice it.
    tx: Producer<Inbound>,
    waker: Waker,
}

impl CommandSender {
    /// Queues a command if there is room.
    ///
    /// # Errors
    /// [`SendError::Stopped`] once the engine thread has exited (including by
    /// panic), [`SendError::Full`] when the inbound ring has no free slot. Both
    /// hand the command back.
    pub fn try_send(&mut self, cmd: Command) -> Result<(), SendError> {
        // Checked first so nothing is queued into a ring nobody will read.
        if self.tx.is_abandoned() {
            return Err(SendError::Stopped(cmd));
        }
        self.tx
            .try_push(Inbound::Command(cmd))
            .map_err(|back| match back {
                Inbound::Command(cmd) => SendError::Full(cmd),
                Inbound::Shutdown => unreachable!("only commands are pushed here"),
            })?;
        self.waker.0.notify();
        Ok(())
    }

    /// Queues a command, busy-waiting while the ring is full.
    ///
    /// Do not call this from the thread that drains the [`EventReceiver`]: with
    /// both rings full it would wait forever. Use [`CommandSender::try_send`]
    /// there and drain events in between.
    ///
    /// # Errors
    /// [`SendError::Stopped`] with the command if the engine thread has exited.
    pub fn send(&mut self, mut cmd: Command) -> Result<(), SendError> {
        let mut backoff = Backoff::new();
        loop {
            match self.try_send(cmd) {
                Ok(()) => return Ok(()),
                Err(SendError::Full(back)) => {
                    cmd = back;
                    backoff.snooze();
                }
                Err(stopped @ SendError::Stopped(_)) => return Err(stopped),
            }
        }
    }

    /// Commands queued but not yet taken by the engine (a snapshot).
    #[must_use]
    pub fn queued(&self) -> usize {
        self.tx.len()
    }

    /// Asks the engine to stop after the commands already queued. Waits for a
    /// free slot, so the same caveat as [`CommandSender::send`] applies.
    pub fn shutdown(mut self) {
        let mut backoff = Backoff::new();
        while self.tx.try_push(Inbound::Shutdown).is_err() {
            if self.tx.is_abandoned() {
                return;
            }
            backoff.snooze();
        }
        self.waker.0.notify();
    }
}

/// Reading end of the engine's outbound ring.
#[derive(Debug)]
pub struct EventReceiver {
    rx: Consumer<SeqEvent>,
}

impl EventReceiver {
    /// Events published but not yet read (a snapshot of outbound occupancy).
    #[must_use]
    pub fn queued(&self) -> usize {
        self.rx.len()
    }

    /// The oldest unread event, if any.
    pub fn try_recv(&mut self) -> Option<SeqEvent> {
        self.rx.try_pop()
    }

    /// Passes up to `max` events to `f` in order; returns how many.
    pub fn recv_batch<F: FnMut(SeqEvent)>(&mut self, max: usize, f: F) -> usize {
        self.rx.pop_batch(max, f)
    }

    /// True once the engine thread has stopped publishing. Events published
    /// before that may still be unread.
    #[must_use]
    pub fn engine_stopped(&self) -> bool {
        self.rx.is_abandoned()
    }

    /// Reads every remaining event until the engine has stopped and the ring is
    /// empty. Call after [`CommandSender::shutdown`] or dropping the sender.
    pub fn drain_until_stopped<F: FnMut(SeqEvent)>(&mut self, mut f: F) {
        let mut backoff = Backoff::new();
        loop {
            if self.rx.pop_batch(usize::MAX, &mut f) > 0 {
                backoff.reset();
            } else if self.rx.is_abandoned() {
                if self.rx.is_empty() {
                    return;
                }
            } else {
                backoff.snooze();
            }
        }
    }
}

/// What the engine thread returns when it stops.
#[derive(Debug)]
pub struct EngineExit<B = OrderBook> {
    /// The engine with its final book and last sequence number.
    pub engine: Engine<B>,
    /// Whether the thread was pinned to the requested core.
    pub pinned: bool,
    /// How many times the thread parked while idle
    /// ([`IdleStrategy::SpinThenPark`]).
    pub parks: u64,
}

/// Join handle of the engine thread.
#[derive(Debug)]
pub struct EngineThread<B = OrderBook> {
    handle: JoinHandle<EngineExit<B>>,
}

impl<B> EngineThread<B> {
    /// True once the thread has exited.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Waits for the thread to exit.
    ///
    /// Keep draining the [`EventReceiver`] (or drop it) first, or the engine may
    /// be waiting on a full outbound ring.
    ///
    /// # Errors
    /// The panic payload if the engine thread panicked.
    pub fn join(self) -> Result<EngineExit<B>, Box<dyn Any + Send + 'static>> {
        self.handle.join()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AccountId, StpMode};
    use crate::types::{OrderId, OrderKind, Price, Qty, Side};

    fn limit(id: u64, side: Side, price: i64, qty: i64) -> Command {
        Command::NewOrder {
            id: OrderId(id),
            side,
            kind: OrderKind::Limit {
                price: Price(price),
            },
            qty: Qty(qty),
            account: AccountId(0),
            stp: StpMode::None,
        }
    }

    #[test]
    fn sequencer_starts_at_one_and_increments() {
        let mut s = Sequencer::new();
        assert_eq!(s.last(), 0);
        assert_eq!(s.next_seq(), 1);
        assert_eq!(s.next_seq(), 2);
        assert_eq!(Sequencer::resume_after(41).next_seq(), 42);
    }

    #[test]
    fn engine_tags_every_event_with_its_command_seq() {
        let mut engine = Engine::new(OrderBook::new());
        let mut out = Vec::new();
        engine.handle(limit(1, Side::Sell, 100, 5), |e| out.push(e));
        engine.handle(limit(2, Side::Buy, 100, 3), |e| out.push(e));
        engine.handle(Command::Cancel { id: OrderId(9) }, |e| out.push(e));
        assert_eq!(engine.last_seq(), 3);
        let seqs: Vec<u64> = out.iter().map(|e| e.seq).collect();
        assert!(seqs.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(seqs.first(), Some(&1));
        assert_eq!(seqs.last(), Some(&3));
        assert!(out
            .iter()
            .any(|e| e.seq == 2 && matches!(e.event, Event::Trade { qty: Qty(3), .. })));
    }

    #[test]
    fn threaded_engine_processes_and_shuts_down_cleanly() {
        let config = EngineConfig {
            inbound_capacity: 8,
            outbound_capacity: 8,
            ..EngineConfig::default()
        };
        let (mut tx, mut rx, thread) = spawn(config).unwrap();
        let mut events = Vec::new();
        let mut cmds = (0..200u64).map(|i| {
            let side = if i % 2 == 0 { Side::Buy } else { Side::Sell };
            limit(i + 1, side, 100, 1)
        });
        let mut pending = cmds.next();
        while let Some(cmd) = pending {
            match tx.try_send(cmd) {
                Ok(()) => pending = cmds.next(),
                Err(_) => {
                    rx.recv_batch(64, |e| events.push(e));
                }
            }
        }
        // Drain until the last command is answered before asking for shutdown:
        // `shutdown` waits for an inbound slot, and with both 8-slot rings full
        // the engine would wait on this (non-draining) thread forever.
        while events.last().map(|e| e.seq) != Some(200) {
            rx.recv_batch(64, |e| events.push(e));
        }
        tx.shutdown();
        rx.drain_until_stopped(|e| events.push(e));
        let exit = thread.join().unwrap();
        assert!(!exit.pinned);
        assert_eq!(exit.engine.last_seq(), 200);
        assert!(exit.engine.book().is_empty());
        assert_eq!(events.last().map(|e| e.seq), Some(200));
        let trades = events
            .iter()
            .filter(|e| matches!(e.event, Event::Trade { .. }))
            .count();
        assert_eq!(trades, 100);
    }

    #[test]
    fn dropping_the_sender_stops_the_engine_after_queued_work() {
        let (mut tx, mut rx, thread) = spawn(EngineConfig::default()).unwrap();
        tx.send(limit(1, Side::Buy, 10, 1)).unwrap();
        tx.send(limit(2, Side::Buy, 11, 1)).unwrap();
        drop(tx);
        let mut n = 0;
        rx.drain_until_stopped(|_| n += 1);
        let exit = thread.join().unwrap();
        assert_eq!(exit.engine.last_seq(), 2);
        assert_eq!(exit.engine.book().order_count(), 2);
        assert!(n >= 2);
    }

    #[test]
    fn dropping_the_receiver_does_not_wedge_the_engine() {
        let config = EngineConfig {
            outbound_capacity: 2,
            ..EngineConfig::default()
        };
        let (mut tx, rx, thread) = spawn(config).unwrap();
        drop(rx);
        for i in 0..100 {
            tx.send(limit(i + 1, Side::Sell, 50 + i as i64, 1)).unwrap();
        }
        tx.shutdown();
        let exit = thread.join().unwrap();
        assert_eq!(exit.engine.last_seq(), 100);
    }

    #[cfg(feature = "affinity")]
    #[test]
    fn pinning_is_reported_when_the_feature_is_on() {
        let config = EngineConfig {
            pin_core: Some(0),
            ..EngineConfig::default()
        };
        let (tx, _rx, thread) = spawn(config).unwrap();
        tx.shutdown();
        assert!(thread.join().unwrap().pinned);
    }

    #[test]
    fn sending_after_the_engine_stopped_is_an_error() {
        // The engine thread drops its inbound end when it exits, normally or by
        // unwinding from a panic; simulate exactly that.
        let (tx, rx) = channel::<Inbound>(8);
        drop(rx);
        let mut sender = CommandSender {
            tx,
            waker: Waker::default(),
        };
        let cmd = limit(1, Side::Buy, 10, 1);
        assert_eq!(sender.try_send(cmd), Err(SendError::Stopped(cmd)));
        assert_eq!(sender.send(cmd), Err(SendError::Stopped(cmd)));
        assert_eq!(sender.queued(), 0);
    }

    #[test]
    fn full_ring_is_reported_as_full() {
        let (tx, _rx) = channel::<Inbound>(1);
        let mut sender = CommandSender {
            tx,
            waker: Waker::default(),
        };
        let cmd = limit(1, Side::Buy, 10, 1);
        sender.try_send(cmd).unwrap();
        assert_eq!(sender.try_send(cmd), Err(SendError::Full(cmd)));
        assert_eq!(SendError::Full(cmd).into_inner(), cmd);
    }

    #[test]
    fn backoff_saturates() {
        let mut b = Backoff::new();
        for _ in 0..20 {
            b.snooze();
        }
        assert_eq!(b.step, Backoff::YIELD_LIMIT + 1);
        b.reset();
        assert_eq!(b.step, 0);
    }
}
