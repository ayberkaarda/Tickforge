//! The bridge: the one thread that talks to the engine.
//!
//! The engine's rings are single-producer/single-consumer, so every connection
//! funnels its validated requests into one bounded queue that only the bridge
//! reads. The bridge owns both ends of the engine, which keeps all
//! gateway-side order state single-threaded and free of locks:
//!
//! - assigns engine [`OrderId`]s and records who owns each live order;
//! - checks ownership of cancels/amends before they reach the engine, and caps
//!   live orders per owner;
//! - cancels every live order of an owner that goes away (socket closed, REST
//!   session expired);
//! - turns engine events into execution reports and routes them to their owner;
//! - applies `BookDelta`/`Trade` events to the market-data mirror and feed;
//! - runs the pre-trade risk checks and keeps each account's exposure
//!   ([`crate::risk`]) at the same point where commands are ordered, so a
//!   check and the send it allows are one step;
//! - records the round-trip latency of every command.
//!
//! Engine sequence numbers are predictable: the bridge is the only sender and
//! the engine numbers commands 1, 2, 3, ... in arrival order, so the n-th
//! command the bridge sends has seq n. Every command yields at least one event
//! and all events of seq n precede those of seq n+1, so seeing seq m on the
//! outbound ring completes every command below m. The last command is complete
//! once the inbound ring is empty and the outbound ring has been drained after
//! that: the engine publishes its consumer index only after it has handled (and
//! published every event of) the whole batch it popped.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use engine::journal::{self, JournalStatus, JournalWriter};
use engine::{
    AccountId, CancelReason, Command, CommandSender, CommandTap, EngineThread, Event,
    EventReceiver, OrderBook, OrderId, OrderKind, RejectReason, SendError, SeqEvent, Side,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::{GatewayConfig, Request};
use crate::md::{MarketData, MdUpdate};
use crate::protocol::{ExecReport, Reason, ReportKind};
use crate::risk::Risk;
use crate::stats::{BridgeTimer, CommandKind, Sample, Stats};

/// A connected WebSocket client that receives execution reports.
///
/// Reports go through an unbounded channel so a burst (a sweep filling
/// hundreds of this client's orders) never disconnects a client that is
/// reading. Growth is bounded by the stall rule: past `soft` unsent reports, a
/// session that has not completed a socket write for `grace` is killed, and
/// past `64 * soft` it is killed regardless.
#[derive(Debug)]
pub(crate) struct Session {
    pub id: u64,
    tx: mpsc::UnboundedSender<ExecReport>,
    pending: AtomicUsize,
    last_progress: Mutex<Instant>,
    soft: usize,
    grace: Duration,
    /// Cancelled when the session must be closed (1008).
    pub kill: CancellationToken,
    /// Cancelled once the socket has ended (see [`Owner::ended`]).
    pub ended: CancellationToken,
}

impl Session {
    pub(crate) fn new(
        id: u64,
        soft: usize,
        grace: Duration,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ExecReport>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Arc::new(Self {
            id,
            tx,
            pending: AtomicUsize::new(0),
            last_progress: Mutex::new(Instant::now()),
            soft: soft.max(1),
            grace,
            kill: CancellationToken::new(),
            ended: CancellationToken::new(),
        });
        (session, rx)
    }

    /// The socket task took one report off the channel.
    pub(crate) fn taken(&self) {
        self.pending.fetch_sub(1, Ordering::AcqRel);
    }

    /// The socket task completed a write.
    pub(crate) fn progressed(&self) {
        *self
            .last_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// Too many unsent reports and no write progress for the grace period.
    pub(crate) fn stalled(&self) -> bool {
        self.pending.load(Ordering::Acquire) > self.soft
            && self
                .last_progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .elapsed()
                > self.grace
    }

    fn push(&self, report: ExecReport) {
        // Count first: the socket task may take the report (and decrement)
        // before `send` returns.
        let n = self.pending.fetch_add(1, Ordering::AcqRel) + 1;
        if self.tx.send(report).is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            return; // socket task gone
        }
        if n > self.soft.saturating_mul(64) || self.stalled() {
            if !self.kill.is_cancelled() {
                tracing::warn!(
                    session = self.id,
                    pending = n,
                    "session not draining reports"
                );
            }
            self.kill.cancel();
        }
    }
}

/// Who owns an order and receives its reports.
#[derive(Debug, Clone)]
pub(crate) struct Owner {
    /// Unique per WebSocket session or REST session. Orders belong to it:
    /// only it may cancel or amend them, and cancel-on-disconnect is per owner.
    pub id: u64,
    /// The trading account (risk limits, position, self-trade prevention).
    pub account: u64,
    /// `None` for REST: reports outside a REST request's own response are not
    /// delivered anywhere.
    pub session: Option<Arc<Session>>,
    /// Cancelled when the owner ends, before the bridge is sent
    /// [`BridgeMsg::OwnerClosed`]. A request authenticated earlier can still
    /// reach the bridge after that message (a REST request racing
    /// `DELETE /session` or expiry); the bridge refuses new orders and amends
    /// from an ended owner, as nothing could cancel them any more.
    pub ended: CancellationToken,
}

pub(crate) type RestReply = oneshot::Sender<Vec<ExecReport>>;

/// A validated request on its way to the bridge.
#[derive(Debug)]
pub(crate) struct Submission {
    pub request: Request,
    pub owner: Owner,
    /// t0: when the gateway accepted the request.
    pub t0: Instant,
    /// For REST: receives every report the command produced about its order.
    pub reply: Option<RestReply>,
    /// Trace span of the request; closed when the command completes.
    pub span: tracing::Span,
}

#[derive(Debug)]
pub(crate) enum BridgeMsg {
    Submit(Submission),
    /// The owner is gone: cancel all its live orders.
    OwnerClosed(u64),
    /// The account ended (ephemeral account's session closed, or named
    /// account expired): its risk state goes once its orders have left the book.
    AccountClosed(u64),
    Shutdown,
}

#[derive(Debug)]
struct OrderInfo {
    owner: Owner,
    client_order_id: u64,
    side: Side,
    price: Option<i64>,
    leaves: i64,
    /// What of the order the book (the bridge's mirror of it) shows, as
    /// (price, lots): the account's own liquidity for self-trade prevention
    /// estimates. Moved only on the events that change the book, so it never
    /// counts more there than the book has.
    shown: Option<(i64, i64)>,
}

#[derive(Debug)]
struct InFlight {
    seq: u64,
    t0: Instant,
    /// When the bridge took the command off its queue.
    t_dequeued: Instant,
    /// When the command was pushed onto the inbound ring.
    t_sent: Instant,
    kind: CommandKind,
    span: tracing::Span,
    /// When the latest event of this command arrived at the bridge.
    t1: Option<Instant>,
    owner: Owner,
    is_new: bool,
    order_id: u64,
    client_order_id: u64,
    reply: Option<RestReply>,
    reports: Vec<ExecReport>,
    /// An amend's risk hold, released when the command completes.
    hold: Option<(Side, i64)>,
}

impl InFlight {
    fn new(owner: Owner, t0: Instant, reply: Option<RestReply>, span: tracing::Span) -> Self {
        let now = Instant::now();
        Self {
            seq: 0,
            t0,
            t_dequeued: now,
            t_sent: now,
            kind: CommandKind::Cancel,
            span,
            t1: None,
            owner,
            is_new: false,
            order_id: 0,
            client_order_id: 0,
            reply,
            reports: Vec::new(),
            hold: None,
        }
    }
}

/// Starts the engine and the bridge thread. Returns the bridge's inbox.
pub(crate) fn start(
    config: &GatewayConfig,
    md: Arc<MarketData>,
    stats: Arc<Stats>,
) -> io::Result<(mpsc::Sender<BridgeMsg>, JoinHandle<()>)> {
    let (tx, inbox) = mpsc::channel(config.command_queue.max(1));
    let bridge = Bridge::new(config, md, stats, inbox)?;
    let handle = thread::Builder::new()
        .name("tickforge-bridge".into())
        .spawn(move || bridge.run())?;
    Ok((tx, handle))
}

const BATCH: usize = 1024;

/// Amends of one order that may wait for the one in flight; past this they
/// are rejected `overloaded`.
const MAX_WAITING_AMENDS: usize = 64;

/// Waiting amends of one owner, over all its orders. The bridge as a whole
/// keeps at most `command_queue` waiting.
const MAX_WAITING_PER_OWNER: usize = 256;

/// Waiting amends handled per pass before the inbox is read again, so a long
/// run of them does not hold back other owners' requests.
const READY_PER_PASS: usize = 64;

/// A running engine and where its sequence and order ids continue.
struct StartedEngine {
    sender: CommandSender,
    events: EventReceiver,
    engine: EngineThread,
    journal: Option<JournalWriter>,
    last_seq: u64,
    max_order_id: u64,
}

/// Starts the engine: in memory, or recovered from `config.journal` and
/// journaling every command from then on.
///
/// Sessions, accounts and order ownership live in the gateway and do not
/// survive a restart, so recovered resting orders have no owner to report
/// to. They are cancelled before the engine starts, as a disconnect would
/// cancel them (cancel-on-disconnect); the cancels go through the journal like
/// any other command, so the journal stays a complete history.
fn start_engine(config: &GatewayConfig) -> io::Result<StartedEngine> {
    let Some(journal_config) = &config.journal else {
        let (sender, events, engine) = engine::spawn(config.engine)?;
        return Ok(StartedEngine {
            sender,
            events,
            engine,
            journal: None,
            last_seq: 0,
            max_order_id: 0,
        });
    };
    let (recovery, mut tap, writer) =
        journal::open::<OrderBook>(journal_config, config.engine.limits)?;
    let report = recovery.report;
    let mut engine = recovery.engine;
    let orphans = engine.book().resting_orders();
    for order in &orphans {
        let cancel = Command::Cancel { id: order.id };
        tap.record(engine.last_seq() + 1, &cancel);
        engine.handle(cancel, |_| {});
    }
    tap.batch_end();
    tracing::info!(
        dir = %journal_config.dir.display(),
        snapshot_seq = report.snapshot_seq,
        replayed = report.replayed,
        last_seq = report.last_seq,
        truncated_bytes = report.truncated_bytes,
        bad_snapshots = report.bad_snapshots,
        cancelled_orphans = orphans.len(),
        "engine recovered from the journal"
    );
    let last_seq = engine.last_seq();
    // A crash may have lost the last few acknowledged commands (ADR 0005),
    // so the journal's highest id may be below ids clients have seen. `open`
    // has already reserved past every id the previous run could have issued,
    // and recorded that durably, so ids continue above it.
    let max_order_id = report.max_order_id;
    let (sender, events, engine) = engine::spawn_engine(config.engine, engine, tap)?;
    Ok(StartedEngine {
        sender,
        events,
        engine,
        journal: Some(writer),
        last_seq,
        max_order_id,
    })
}

struct Bridge {
    sender: Option<CommandSender>,
    events: EventReceiver,
    engine: Option<EngineThread>,
    inbox: mpsc::Receiver<BridgeMsg>,
    md: Arc<MarketData>,
    stats: Arc<Stats>,
    max_open_orders: usize,
    risk: Risk,
    /// See [`GatewayConfig::bridge_busy_poll`].
    busy_poll: Duration,
    next_order_id: u64,
    next_engine_seq: u64,
    /// The journal writer, when the engine is journaled; joined after the
    /// engine on shutdown.
    journal: Option<JournalWriter>,
    journal_status: Option<Arc<JournalStatus>>,
    journal_failure_logged: bool,
    orders: HashMap<u64, OrderInfo>,
    /// Live order ids per owner id.
    by_owner: HashMap<u64, HashSet<u64>>,
    in_flight: VecDeque<InFlight>,
    /// Cancelled orders the book still shows (account, side, (price, lots)):
    /// the risk view keeps them as the account's until their level update,
    /// or the end of their command.
    unshown: Vec<(u64, Side, (i64, i64))>,
    /// Orders with an amend in flight, and the amends of each waiting for it
    /// (see [`Self::submit`]).
    amending: HashMap<u64, VecDeque<Submission>>,
    /// Waiting amends whose turn has come, handled before the inbox.
    ready: VecDeque<Submission>,
    /// Amends waiting in `amending` or `ready`, per owner and in all.
    waiting_by_owner: HashMap<u64, usize>,
    waiting: usize,
    /// Cap on `waiting` (`command_queue`).
    max_waiting: usize,
    /// `Shutdown` received: nothing new is sent; waiting amends are rejected.
    stopping: bool,
    /// Commands not yet accepted by a full inbound ring, in order. Input is
    /// not read while this is non-empty.
    backlog: VecDeque<(Command, InFlight)>,
    scratch: Vec<SeqEvent>,
    md_buf: Vec<(u64, MdUpdate)>,
    samples: Vec<Sample>,
}

/// Spin, then yield, then (only when `hot` is false) short sleeps while
/// waiting. The yield phase is long because sleeps are coarse on some
/// platforms (about 1 ms on Windows) and an in-flight command normally
/// completes within microseconds.
///
/// While the bridge is `hot` (see `GatewayConfig::bridge_busy_poll`) it
/// never sleeps, trading a core for not paying a thread wake-up per command.
struct Idle(u32);

impl Idle {
    fn snooze(&mut self, hot: bool) {
        match self.0 {
            0..=6 => (0..1u32 << self.0).for_each(|_| std::hint::spin_loop()),
            _ if hot => thread::yield_now(),
            7..=1_000 => thread::yield_now(),
            _ => thread::sleep(Duration::from_micros(50)),
        }
        self.0 = self.0.saturating_add(1);
    }
}

/// Delivers a report that is the whole answer to a request, counting rejects.
fn reply_now(stats: &Stats, owner: &Owner, reply: Option<RestReply>, report: ExecReport) {
    if let Some(reason) = report
        .reason
        .filter(|_| report.kind == ReportKind::Rejected)
    {
        stats.reject(reason);
    }
    if let Some(reply) = reply {
        let _ = reply.send(vec![report]);
    } else if let Some(s) = &owner.session {
        s.push(report);
    }
}

const fn engine_reason(reason: RejectReason) -> Reason {
    match reason {
        RejectReason::DuplicateId => Reason::DuplicateId,
        RejectReason::UnknownId => Reason::UnknownOrder,
        RejectReason::NonPositiveQty => Reason::InvalidQty,
        RejectReason::NonPositivePrice => Reason::InvalidPrice,
        RejectReason::QtyTooLarge => Reason::QtyTooLarge,
        RejectReason::PriceOutOfRange => Reason::PriceOutOfRange,
    }
}

/// The engine account of a gateway account, for self-trade prevention.
/// Gateway ids (accounts and sessions share one counter) count up from 1 and
/// map onto the same engine id, so two accounts never share one. `None` past
/// `u32::MAX` (four billion ids): such an account cannot trade until restart.
fn account_of(account: u64) -> Option<AccountId> {
    u32::try_from(account).ok().map(AccountId)
}

impl Bridge {
    /// Starts the engine; the bridge reads its requests from `inbox`.
    fn new(
        config: &GatewayConfig,
        md: Arc<MarketData>,
        stats: Arc<Stats>,
        inbox: mpsc::Receiver<BridgeMsg>,
    ) -> io::Result<Self> {
        let started = start_engine(config)?;
        if let Some(journal) = &started.journal {
            stats.set_journal(journal.status());
        }
        let (sender, events, engine) = (started.sender, started.events, started.engine);
        Ok(Self {
            sender: Some(sender),
            events,
            engine: Some(engine),
            inbox,
            md,
            stats,
            max_open_orders: config.max_open_orders,
            risk: Risk::new(config.risk),
            busy_poll: config.bridge_busy_poll,
            next_order_id: started
                .max_order_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("order ids are exhausted"))?,
            next_engine_seq: started.last_seq + 1,
            journal_status: started.journal.as_ref().map(JournalWriter::status),
            journal: started.journal,
            journal_failure_logged: false,
            orders: HashMap::new(),
            by_owner: HashMap::new(),
            in_flight: VecDeque::new(),
            unshown: Vec::new(),
            amending: HashMap::new(),
            ready: VecDeque::new(),
            waiting_by_owner: HashMap::new(),
            waiting: 0,
            max_waiting: config.command_queue.max(1),
            stopping: false,
            backlog: VecDeque::new(),
            scratch: Vec::with_capacity(BATCH),
            md_buf: Vec::with_capacity(BATCH),
            samples: Vec::with_capacity(BATCH),
        })
    }

    fn sender(&mut self) -> &mut CommandSender {
        self.sender.as_mut().expect("sender lives until shutdown")
    }

    fn run(mut self) {
        let mut idle = Idle(0);
        let mut last_work = Instant::now();
        // End of the previous pass when it ended by polling (not parking).
        let mut polled_since: Option<Instant> = None;
        loop {
            let pass = Instant::now();
            if let Some(since) = polled_since.take() {
                self.stats
                    .bridge_time(BridgeTimer::Gap, pass.saturating_duration_since(since));
            }
            let mut progressed = self.retry_backlog();

            progressed |= self.take_ready();

            if !self.stopping {
                let mut taken = 0;
                while self.backlog.is_empty() && taken < BATCH {
                    match self.inbox.try_recv() {
                        Ok(BridgeMsg::Shutdown) | Err(mpsc::error::TryRecvError::Disconnected) => {
                            self.stopping = true;
                            break;
                        }
                        Ok(msg) => self.handle(msg),
                        Err(mpsc::error::TryRecvError::Empty) => break,
                    }
                    taken += 1;
                }
                progressed |= taken > 0;
            }

            progressed |= self.drain() > 0;

            // Completion of the last commands (see the module docs for why
            // this order of checks is sound).
            if !self.in_flight.is_empty() && self.backlog.is_empty() && self.sender().queued() == 0
            {
                if self.drain() == 0 {
                    while let Some(done) = self.in_flight.pop_front() {
                        self.finish(done);
                    }
                }
                progressed = true;
            }
            self.flush_samples();
            let end = Instant::now();
            self.stats
                .bridge_time(BridgeTimer::Work, end.saturating_duration_since(pass));
            polled_since = Some(end);

            if progressed {
                idle = Idle(0);
                last_work = end;
                continue;
            }
            let hot = last_work.elapsed() < self.busy_poll;
            if self.in_flight.is_empty() && self.backlog.is_empty() && self.ready.is_empty() {
                if self.stopping {
                    break;
                }
                if hot {
                    // Recently busy: poll the inbox instead of parking, so
                    // the next command does not wait for a thread wake-up.
                    idle.snooze(true);
                    continue;
                }
                // Nothing outstanding: no engine event can arrive until we
                // send a command, so block on the inbox.
                polled_since = None;
                match self.inbox.blocking_recv() {
                    Some(BridgeMsg::Shutdown) | None => self.stopping = true,
                    Some(msg) => self.handle(msg),
                }
                idle = Idle(0);
                last_work = Instant::now();
                continue;
            }
            idle.snooze(hot);
        }
        self.stop();
    }

    /// Everything sent to the engine is complete. Reject what is still queued,
    /// stop the engine and publish anything it emitted on the way out.
    fn stop(mut self) {
        self.inbox.close();
        while let Ok(msg) = self.inbox.try_recv() {
            if let BridgeMsg::Submit(sub) = msg {
                self.refuse(sub, Reason::ShuttingDown);
            }
        }
        if let Some(sender) = self.sender.take() {
            sender.shutdown();
        }
        let mut late = Vec::new();
        self.events.drain_until_stopped(|e| late.push(e));
        let arrived = Instant::now();
        for e in late {
            self.on_event(e, arrived);
        }
        self.publish_md();
        while let Some(done) = self.in_flight.pop_front() {
            self.finish(done);
        }
        let waiting = self.amending.drain().flat_map(|(_, q)| q);
        for sub in self.ready.drain(..).chain(waiting).collect::<Vec<_>>() {
            self.refuse(sub, Reason::ShuttingDown);
        }
        self.flush_samples();
        if let Some(engine) = self.engine.take() {
            match engine.join() {
                Ok(exit) => tracing::info!(last_seq = exit.engine.last_seq(), "engine stopped"),
                Err(_) => tracing::error!("engine thread panicked"),
            }
        }
        // The writer finishes once the engine thread (which owned the tap) is
        // gone: everything written, synced and snapshotted.
        if let Some(journal) = self.journal.take() {
            let status = journal.status();
            match journal.join() {
                Ok(()) => tracing::info!(
                    durable_seq = status.durable_seq(),
                    snapshot_seq = status.snapshot_seq(),
                    "journal closed"
                ),
                Err(err) => tracing::error!(error = %err, "journal writer failed"),
            }
        }
    }

    /// A reject of `request` from `owner` made by the bridge itself, with
    /// the order's client id when the order is known and `owner`'s.
    fn local_reject(&self, request: &Request, owner: u64, reason: Reason) -> ExecReport {
        match *request {
            Request::New {
                client_order_id, ..
            } => ExecReport::rejected(None, client_order_id, reason),
            Request::Cancel { order_id } | Request::Amend { order_id, .. } => {
                let client_order_id = self
                    .orders
                    .get(&order_id)
                    .filter(|o| o.owner.id == owner)
                    .map_or(0, |o| o.client_order_id);
                ExecReport::rejected(Some(order_id), client_order_id, reason)
            }
        }
    }

    /// Rejects a request the bridge will not handle.
    fn refuse(&self, sub: Submission, reason: Reason) {
        let report = self.local_reject(&sub.request, sub.owner.id, reason);
        reply_now(&self.stats, &sub.owner, sub.reply, report);
    }

    /// Handles the waiting amends whose turn has come (sends them, or once
    /// stopping rejects them: nothing new reaches the engine after
    /// `Shutdown`), at most [`READY_PER_PASS`]. Returns whether there were
    /// any.
    fn take_ready(&mut self) -> bool {
        let mut taken = 0;
        while self.backlog.is_empty() && taken < READY_PER_PASS {
            let Some(sub) = self.ready.pop_front() else {
                break;
            };
            taken += 1;
            // Waiting until now (in `amending`, then `ready`).
            self.waiting -= 1;
            if let Some(n) = self.waiting_by_owner.get_mut(&sub.owner.id) {
                *n -= 1;
                if *n == 0 {
                    self.waiting_by_owner.remove(&sub.owner.id);
                }
            }
            if self.stopping {
                if let Request::Amend { order_id, .. } = sub.request {
                    self.release(order_id);
                }
                self.refuse(sub, Reason::ShuttingDown);
            } else {
                self.submit(sub, true);
            }
        }
        taken > 0
    }

    /// True once the journal writer has failed; logs the error once.
    fn journal_failed(&mut self) -> bool {
        let Some(status) = &self.journal_status else {
            return false;
        };
        if !status.failed() {
            return false;
        }
        if !self.journal_failure_logged {
            self.journal_failure_logged = true;
            tracing::error!(
                error = status.error().unwrap_or_default(),
                durable_seq = status.durable_seq(),
                "journal writer failed; rejecting new orders and amends until restart"
            );
        }
        true
    }

    fn handle(&mut self, msg: BridgeMsg) {
        match msg {
            BridgeMsg::Submit(sub) => self.submit(sub, false),
            BridgeMsg::OwnerClosed(owner) => self.cancel_all(owner),
            BridgeMsg::AccountClosed(account) => self.risk.close(account),
            BridgeMsg::Shutdown => self.stopping = true,
        }
    }

    fn insert_order(&mut self, id: u64, info: OrderInfo) {
        self.risk.opened(info.owner.account, info.side, info.leaves);
        self.by_owner.entry(info.owner.id).or_default().insert(id);
        self.orders.insert(id, info);
    }

    fn remove_order(&mut self, id: u64) -> Option<OrderInfo> {
        let info = self.orders.remove(&id)?;
        if let Some(set) = self.by_owner.get_mut(&info.owner.id) {
            set.remove(&id);
            if set.is_empty() {
                self.by_owner.remove(&info.owner.id);
            }
        }
        self.risk
            .reshow(info.owner.account, info.side, info.shown, None);
        self.risk
            .released(info.owner.account, info.side, info.leaves);
        Some(info)
    }

    fn cancel_all(&mut self, owner: u64) {
        let Some(ids) = self.by_owner.get(&owner) else {
            return;
        };
        let mut ids: Vec<u64> = ids.iter().copied().collect();
        ids.sort_unstable();
        tracing::debug!(owner, orders = ids.len(), "owner closed, cancelling orders");
        for id in ids {
            let Some(info) = self.orders.get(&id) else {
                continue;
            };
            let mut flight = InFlight::new(
                info.owner.clone(),
                Instant::now(),
                None,
                tracing::Span::none(),
            );
            flight.order_id = id;
            flight.client_order_id = info.client_order_id;
            self.send(Command::Cancel { id: OrderId(id) }, flight);
        }
    }

    /// Handles a request. An amend waits while an earlier amend of the same
    /// order is still in flight, and is checked once that one has completed:
    /// the engine applies it to the price and quantity the earlier one left,
    /// which the bridge only knows then. `released`: the request waited and
    /// its turn has come.
    fn submit(&mut self, sub: Submission, released: bool) {
        let amended = match sub.request {
            Request::Amend { order_id, .. } => Some(order_id),
            Request::New { .. } | Request::Cancel { .. } => None,
        };
        // An ended owner or a failed journal is refused before an amend can
        // wait (see `submit_now`).
        let refused = sub.owner.ended.is_cancelled() || self.journal_failed();
        if let Some(id) = amended.filter(|_| !released && !refused) {
            let owned = self
                .orders
                .get(&id)
                .is_some_and(|info| info.owner.id == sub.owner.id);
            if owned && self.amending.contains_key(&id) {
                let owner = sub.owner.id;
                let of_owner = self.waiting_by_owner.get(&owner).copied().unwrap_or(0);
                let queue = self.amending.get_mut(&id).expect("checked");
                if queue.len() >= MAX_WAITING_AMENDS
                    || of_owner >= MAX_WAITING_PER_OWNER
                    || self.waiting >= self.max_waiting
                {
                    self.refuse(sub, Reason::Overloaded);
                } else {
                    queue.push_back(sub);
                    *self.waiting_by_owner.entry(owner).or_default() += 1;
                    self.waiting += 1;
                }
                return;
            }
        }
        if !self.submit_now(sub) && released {
            if let Some(id) = amended {
                self.release(id);
            }
        }
    }

    /// The amend in flight for order `id` completed (or was never sent): the
    /// next one waiting for it gets its turn.
    fn release(&mut self, id: u64) {
        match self.amending.get_mut(&id).and_then(VecDeque::pop_front) {
            Some(next) => self.ready.push_back(next),
            None => {
                self.amending.remove(&id);
            }
        }
    }

    /// Checks a request and sends it, or rejects it. Returns whether it was
    /// sent (or queued for the ring).
    fn submit_now(&mut self, sub: Submission) -> bool {
        let Submission {
            request,
            owner,
            t0,
            reply,
            span,
        } = sub;
        // An ended owner's orders are being cancelled (`OwnerClosed` is
        // queued behind this request or already handled); nothing could
        // cancel what it adds now. Fail closed as well once the journal
        // cannot record commands: new orders and amends would be acknowledged
        // and then forgotten by the next restart. Cancels still go through
        // (they only reduce risk).
        if !matches!(request, Request::Cancel { .. })
            && (owner.ended.is_cancelled() || self.journal_failed())
        {
            let report = self.local_reject(&request, owner.id, Reason::ShuttingDown);
            reply_now(&self.stats, &owner, reply, report);
            return false;
        }
        let mut flight = InFlight::new(owner, t0, reply, span);
        let cmd = match request {
            Request::New {
                client_order_id,
                side,
                kind,
                qty,
                stp,
            } => {
                let open = self.by_owner.get(&flight.owner.id).map_or(0, HashSet::len);
                let account = account_of(flight.owner.account);
                let checked = if open >= self.max_open_orders {
                    Err(Reason::TooManyOrders)
                } else if account.is_none() || self.next_order_id.checked_add(1).is_none() {
                    // An account outside the engine's id range, or no order id
                    // left that would not wrap around to ids already handed out.
                    Err(Reason::ShuttingDown)
                } else {
                    self.risk
                        .check_new(flight.owner.account, side, (kind, stp), qty.0)
                };
                let (Ok(()), Some(account)) = (checked, account) else {
                    let reason = checked.err().unwrap_or(Reason::ShuttingDown);
                    let report = ExecReport::rejected(None, client_order_id, reason);
                    reply_now(&self.stats, &flight.owner, flight.reply, report);
                    return false;
                };
                let id = self.next_order_id;
                self.next_order_id += 1;
                let price = match kind {
                    OrderKind::Limit { price } => Some(price.0),
                    OrderKind::Market => None,
                };
                self.insert_order(
                    id,
                    OrderInfo {
                        owner: flight.owner.clone(),
                        client_order_id,
                        side,
                        price,
                        leaves: qty.0,
                        shown: None,
                    },
                );
                flight.is_new = true;
                flight.kind = CommandKind::New;
                flight.order_id = id;
                flight.client_order_id = client_order_id;
                Command::NewOrder {
                    id: OrderId(id),
                    side,
                    kind,
                    qty,
                    account,
                    stp,
                }
            }
            Request::Cancel { order_id } | Request::Amend { order_id, .. } => {
                let owned = self
                    .orders
                    .get(&order_id)
                    .filter(|info| info.owner.id == flight.owner.id);
                let Some(info) = owned else {
                    let report = ExecReport::rejected(Some(order_id), 0, Reason::UnknownOrder);
                    reply_now(&self.stats, &flight.owner, flight.reply, report);
                    return false;
                };
                flight.order_id = order_id;
                flight.client_order_id = info.client_order_id;
                if let Request::Amend { price, qty, .. } = request {
                    let side = info.side;
                    let account = flight.owner.account;
                    let checked = self.risk.check_amend(
                        account,
                        side,
                        (info.price, info.leaves),
                        price.map(|p| p.0),
                        qty.0,
                    );
                    match checked {
                        Err(reason) => {
                            let report = ExecReport::rejected(
                                Some(order_id),
                                flight.client_order_id,
                                reason,
                            );
                            reply_now(&self.stats, &flight.owner, flight.reply, report);
                            return false;
                        }
                        Ok(()) => {
                            self.risk.hold(account, side, qty.0);
                            flight.hold = Some((side, qty.0));
                        }
                    }
                    flight.kind = CommandKind::Amend;
                }
                match request {
                    Request::Amend { price, qty, .. } => Command::Amend {
                        id: OrderId(order_id),
                        new_price: price,
                        new_qty: qty,
                    },
                    Request::Cancel { .. } | Request::New { .. } => Command::Cancel {
                        id: OrderId(order_id),
                    },
                }
            }
        };
        if flight.kind == CommandKind::Amend {
            // Before sending: a send that fails releases it.
            self.amending.entry(flight.order_id).or_default();
        }
        self.send(cmd, flight);
        true
    }

    /// Sends now, or appends to the backlog (keeping order) if anything is
    /// already waiting or the ring is full.
    fn send(&mut self, cmd: Command, flight: InFlight) {
        if self.backlog.is_empty() {
            if let Some(back) = self.try_send(cmd, flight) {
                self.backlog.push_back(back);
            }
        } else {
            self.backlog.push_back((cmd, flight));
        }
    }

    /// Returns the command if the ring is full.
    fn try_send(&mut self, cmd: Command, mut flight: InFlight) -> Option<(Command, InFlight)> {
        match self.sender().try_send(cmd) {
            Ok(()) => {
                flight.t_sent = Instant::now();
                flight.seq = self.next_engine_seq;
                self.next_engine_seq += 1;
                self.stats.command_sent(flight.kind);
                let queued = self.sender().queued();
                self.stats.inbound_occupancy(queued);
                self.in_flight.push_back(flight);
                None
            }
            Err(SendError::Full(cmd)) => Some((cmd, flight)),
            Err(SendError::Stopped(_)) => {
                if let Some((side, qty)) = flight.hold {
                    self.risk.unhold(flight.owner.account, side, qty);
                }
                if flight.kind == CommandKind::Amend {
                    self.release(flight.order_id);
                }
                if flight.is_new {
                    self.remove_order(flight.order_id);
                }
                let report = ExecReport::rejected(
                    Some(flight.order_id),
                    flight.client_order_id,
                    Reason::ShuttingDown,
                );
                reply_now(&self.stats, &flight.owner, flight.reply, report);
                None
            }
        }
    }

    fn retry_backlog(&mut self) -> bool {
        let mut sent = false;
        while let Some((cmd, flight)) = self.backlog.pop_front() {
            if let Some(back) = self.try_send(cmd, flight) {
                self.backlog.push_front(back);
                break;
            }
            sent = true;
        }
        sent
    }

    /// Reads one batch of engine events and handles them. Returns how many.
    fn drain(&mut self) -> usize {
        let mut batch = std::mem::take(&mut self.scratch);
        self.stats.outbound_occupancy(self.events.queued());
        let n = self.events.recv_batch(BATCH, |e| batch.push(e));
        if n > 0 {
            let arrived = Instant::now();
            for e in batch.drain(..) {
                self.on_event(e, arrived);
            }
            self.publish_md();
        }
        self.scratch = batch;
        n
    }

    fn publish_md(&mut self) {
        if !self.md_buf.is_empty() {
            let start = Instant::now();
            self.md.publish(&self.md_buf);
            self.stats
                .bridge_time(BridgeTimer::MdPublish, start.elapsed());
            self.md_buf.clear();
        }
    }

    /// The book now reflects order `id` at level `at` (`None`: wherever it
    /// is, once its command has completed).
    fn show(&mut self, id: u64, at: Option<(Side, i64)>) {
        let Some(info) = self.orders.get_mut(&id) else {
            return;
        };
        let Some(price) = info.price else {
            return;
        };
        let shown = match at {
            Some((side, _)) if side != info.side => return,
            Some((_, level)) if level != price => match info.shown {
                // The order left its old level (amended to a new price).
                Some((old, _)) if old == level => None,
                _ => return,
            },
            _ => Some((price, info.leaves)).filter(|&(_, q)| q > 0),
        };
        self.risk
            .reshow(info.owner.account, info.side, info.shown, shown);
        info.shown = shown;
    }

    fn finish(&mut self, done: InFlight) {
        for (account, side, shown) in self.unshown.drain(..) {
            self.risk.unshow(account, side, shown);
        }
        // A limit order still live once its command has completed rests
        // where the book shows it.
        if done.is_new || done.kind == CommandKind::Amend {
            self.show(done.order_id, None);
        }
        if let Some((side, qty)) = done.hold {
            self.risk.unhold(done.owner.account, side, qty);
        }
        if done.kind == CommandKind::Amend {
            self.release(done.order_id);
        }
        let t1 = done.t1.unwrap_or_else(Instant::now);
        let sample = Sample {
            total: t1.saturating_duration_since(done.t0),
            stages: [
                done.t_dequeued.saturating_duration_since(done.t0),
                done.t_sent.saturating_duration_since(done.t_dequeued),
                t1.saturating_duration_since(done.t_sent),
            ],
        };
        self.samples.push(sample);
        if !done.span.is_disabled() {
            let us = |d: Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
            done.span.record("order_id", done.order_id);
            done.span.record("engine_seq", done.seq);
            done.span.record("latency_us", us(sample.total));
            done.span.record("inbox_us", us(sample.stages[0]));
            done.span.record("engine_us", us(sample.stages[2]));
        }
        if let Some(reply) = done.reply {
            let _ = reply.send(done.reports);
        }
    }

    fn flush_samples(&mut self) {
        if !self.samples.is_empty() {
            let start = Instant::now();
            self.stats.record(&self.samples);
            self.stats.bridge_time(BridgeTimer::Record, start.elapsed());
            self.samples.clear();
        }
    }

    /// Delivers a report to an order's owner. REST reports only reach the
    /// response of the request currently being processed, and only when they
    /// concern the order that request names.
    fn route(&mut self, owner: &Owner, report: ExecReport) {
        match &owner.session {
            Some(s) => s.push(report),
            None => {
                if let Some(cur) = self.in_flight.front_mut() {
                    if cur.reply.is_some()
                        && cur.owner.id == owner.id
                        && report.order_id == Some(cur.order_id)
                    {
                        cur.reports.push(report);
                    }
                }
            }
        }
    }

    fn on_event(&mut self, se: SeqEvent, arrived: Instant) {
        let seq = se.seq;
        while self.in_flight.front().is_some_and(|f| f.seq < seq) {
            let done = self.in_flight.pop_front().expect("checked");
            self.finish(done);
        }
        match self.in_flight.front_mut() {
            Some(cur) if cur.seq == seq => {
                if cur.t1.replace(arrived).is_none() {
                    self.risk.expire_trade_anchor();
                }
            }
            _ => debug_assert!(false, "event for a command the bridge did not send"),
        }
        let base = |kind, id: u64, info: &OrderInfo| ExecReport {
            kind,
            order_id: Some(id),
            client_order_id: info.client_order_id,
            side: Some(info.side),
            price: info.price,
            last_qty: 0,
            leaves_qty: info.leaves,
            reason: None,
            engine_seq: seq,
        };
        match se.event {
            Event::Accepted { id, .. } => {
                if let Some(info) = self.orders.get(&id.0) {
                    let report = base(ReportKind::Ack, id.0, info);
                    let owner = info.owner.clone();
                    self.route(&owner, report);
                }
            }
            Event::Trade {
                maker_id,
                taker_id,
                price,
                qty,
                aggressor,
            } => {
                let account = |id: OrderId| self.orders.get(&id.0).map(|o| o.owner.account);
                self.risk
                    .on_trade(price.0, account(maker_id), account(taker_id));
                self.md_buf.push((
                    seq,
                    MdUpdate::Trade {
                        price: price.0,
                        qty: qty.0,
                        aggressor,
                    },
                ));
                for id in [maker_id.0, taker_id.0] {
                    let Some(info) = self.orders.get_mut(&id) else {
                        continue;
                    };
                    info.leaves -= qty.0;
                    self.risk.filled(info.owner.account, info.side, qty.0);
                    // A fill takes lots out of the book: show at most what is left.
                    let shown = info.shown.map(|(p, q)| (p, q.min(info.leaves)));
                    self.risk
                        .reshow(info.owner.account, info.side, info.shown, shown);
                    info.shown = shown;
                    let kind = if info.leaves > 0 {
                        ReportKind::PartialFill
                    } else {
                        ReportKind::Fill
                    };
                    let mut report = base(kind, id, info);
                    report.price = Some(price.0);
                    report.last_qty = qty.0;
                    let owner = info.owner.clone();
                    if kind == ReportKind::Fill {
                        self.remove_order(id);
                    }
                    self.route(&owner, report);
                }
            }
            Event::Cancelled { id, reason, .. } => {
                // The level update follows (after any trades of the same
                // sweep): until then the book still shows the order as the
                // account's.
                if let Some(info) = self.orders.get_mut(&id.0) {
                    if let Some(shown) = info.shown.take() {
                        self.unshown.push((info.owner.account, info.side, shown));
                    }
                }
                if let Some(info) = self.remove_order(id.0) {
                    let mut report = base(ReportKind::Cancelled, id.0, &info);
                    report.leaves_qty = 0;
                    report.reason = Some(match reason {
                        CancelReason::UserRequested => Reason::UserRequested,
                        CancelReason::NoLiquidity => Reason::NoLiquidity,
                        CancelReason::SelfTrade => Reason::SelfTrade,
                    });
                    self.route(&info.owner, report);
                }
            }
            Event::Rejected { id, reason } => {
                let Some(cur) = self.in_flight.front() else {
                    return;
                };
                let (owner, client_order_id, is_new) =
                    (cur.owner.clone(), cur.client_order_id, cur.is_new);
                if is_new {
                    self.remove_order(id.0);
                }
                let reason = engine_reason(reason);
                self.stats.reject(reason);
                let mut report = ExecReport::rejected(Some(id.0), client_order_id, reason);
                report.engine_seq = seq;
                self.route(&owner, report);
            }
            Event::Amended { id, price, qty, .. } => {
                if let Some(info) = self.orders.get_mut(&id.0) {
                    self.risk
                        .resized(info.owner.account, info.side, qty.0 - info.leaves);
                    // The level update follows: until then the book shows at
                    // most the old quantity at the old price.
                    let shown = info.shown.map(|(p, q)| {
                        if p == price.0 {
                            (p, q.min(qty.0))
                        } else {
                            (p, q)
                        }
                    });
                    self.risk
                        .reshow(info.owner.account, info.side, info.shown, shown);
                    info.shown = shown;
                    info.price = Some(price.0);
                    info.leaves = qty.0;
                    let report = base(ReportKind::Amended, id.0, info);
                    let owner = info.owner.clone();
                    self.route(&owner, report);
                }
            }
            Event::BookDelta { side, price, qty } => {
                let risk = &mut self.risk;
                self.unshown.retain(|&(account, s, shown)| {
                    let here = s == side && shown.0 == price.0;
                    if here {
                        risk.unshow(account, s, shown);
                    }
                    !here
                });
                self.risk.on_level(side, price.0, qty.0);
                // The order of the command being handled entering, changing or
                // leaving this level.
                if let Some(id) = self.in_flight.front().map(|f| f.order_id) {
                    self.show(id, Some((side, price.0)));
                }
                self.md_buf.push((
                    seq,
                    MdUpdate::Level {
                        side,
                        price: price.0,
                        qty: qty.0,
                    },
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::RiskConfig;
    use engine::{Price, Qty, StpMode};

    /// A WebSocket-like owner whose account id is its owner id.
    struct Client {
        owner: Owner,
        rx: mpsc::UnboundedReceiver<ExecReport>,
    }

    impl Client {
        fn new(id: u64) -> Self {
            let (session, rx) = Session::new(id, 1 << 20, Duration::from_secs(60));
            Self {
                owner: Owner {
                    id,
                    account: id,
                    ended: session.ended.clone(),
                    session: Some(session),
                },
                rx,
            }
        }

        fn reports(&mut self) -> Vec<ExecReport> {
            let mut out = Vec::new();
            while let Ok(r) = self.rx.try_recv() {
                out.push(r);
            }
            out
        }

        /// The id of the last order acknowledged.
        fn acked(&mut self) -> u64 {
            self.reports()
                .iter()
                .rev()
                .find(|r| r.kind == ReportKind::Ack)
                .and_then(|r| r.order_id)
                .expect("an ack")
        }
    }

    fn bridge(risk: RiskConfig) -> Bridge {
        bridge_with(GatewayConfig {
            risk,
            ..GatewayConfig::default()
        })
    }

    fn bridge_with(config: GatewayConfig) -> Bridge {
        let (_tx, inbox) = mpsc::channel(1);
        let md = Arc::new(MarketData::new(config.md_buffer));
        Bridge::new(&config, md, Arc::new(Stats::new()), inbox).unwrap()
    }

    fn limit(client_order_id: u64, side: Side, price: i64, qty: i64) -> Request {
        Request::New {
            client_order_id,
            side,
            kind: OrderKind::Limit {
                price: Price(price),
            },
            qty: Qty(qty),
            stp: StpMode::None,
        }
    }

    fn amend(order_id: u64, price: Option<i64>, qty: i64) -> Request {
        Request::Amend {
            order_id,
            price: price.map(Price),
            qty: Qty(qty),
        }
    }

    impl Bridge {
        /// Handles `request` from `client` without reading engine events, as
        /// within one pass over a busy inbox.
        fn put(&mut self, client: &Client, request: Request) {
            self.handle(BridgeMsg::Submit(Submission {
                request,
                owner: client.owner.clone(),
                t0: Instant::now(),
                reply: None,
                span: tracing::Span::none(),
            }));
        }

        /// Handles exactly one engine event, waiting for it.
        fn step(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut got = None;
                self.events.recv_batch(1, |e| got = Some(e));
                if let Some(e) = got {
                    self.on_event(e, Instant::now());
                    return;
                }
                assert!(Instant::now() < deadline, "no engine event");
                thread::yield_now();
            }
        }

        /// Completes every command sent, without handling released amends.
        fn complete(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                self.retry_backlog();
                self.drain();
                if self.in_flight.is_empty() && self.backlog.is_empty() {
                    return;
                }
                if self.backlog.is_empty() && self.sender().queued() == 0 && self.drain() == 0 {
                    while let Some(done) = self.in_flight.pop_front() {
                        self.finish(done);
                    }
                }
                assert!(Instant::now() < deadline, "the engine did not answer");
                thread::yield_now();
            }
        }

        /// Runs until every command sent has completed.
        fn settle(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                self.retry_backlog();
                self.take_ready();
                self.drain();
                if self.in_flight.is_empty() && self.backlog.is_empty() && self.ready.is_empty() {
                    return;
                }
                if self.backlog.is_empty() && self.sender().queued() == 0 && self.drain() == 0 {
                    while let Some(done) = self.in_flight.pop_front() {
                        self.finish(done);
                    }
                }
                assert!(Instant::now() < deadline, "the engine did not answer");
                thread::yield_now();
            }
        }
    }

    #[test]
    fn account_ids_never_alias() {
        assert_ne!(account_of(1), account_of(1 << 32));
        assert_ne!(account_of(u64::from(u32::MAX)), account_of(u64::MAX));
    }

    /// The second amend carries no price: the engine applies it at the price
    /// the first one set, so that is the price it must be checked at.
    #[test]
    fn an_amend_is_checked_at_the_price_an_earlier_amend_sets() {
        let mut b = bridge(RiskConfig {
            max_notional: 1_000,
            ..RiskConfig::disabled()
        });
        let mut a = Client::new(1);
        b.put(&a, limit(1, Side::Sell, 50, 10));
        b.settle();
        let id = a.acked();
        b.put(&a, amend(id, Some(100), 10)); // 1,000: at the limit
        b.put(&a, amend(id, None, 20)); // 2,000 at the new price
        b.settle();
        let info = &b.orders[&id];
        let notional = info.leaves * info.price.unwrap();
        assert!(notional <= 1_000, "resting notional {notional}");
        let rejects: Vec<_> = a
            .reports()
            .iter()
            .filter(|r| r.kind == ReportKind::Rejected)
            .map(|r| r.reason)
            .collect();
        assert_eq!(rejects, vec![Some(Reason::MaxNotional)]);
    }

    /// Each round, a fill and an amend that the bridge thinks keeps the
    /// quantity reach the engine together: the engine resets the open
    /// quantity after the fill. One such window may pass the limit; repeating
    /// it must not take the account any further.
    #[test]
    fn amends_racing_fills_cannot_accumulate_exposure() {
        let mut b = bridge(RiskConfig {
            max_position: 10,
            ..RiskConfig::disabled()
        });
        let mut seller = Client::new(1);
        b.put(&seller, limit(1, Side::Sell, 100, 10));
        b.settle();
        let id = seller.acked();
        for round in 0..3 {
            let buyer = Client::new(10 + round);
            b.put(&buyer, limit(1, Side::Buy, 100, 9));
            b.put(&seller, amend(id, None, 10));
            b.settle();
            let v = b.risk.view(1).unwrap_or_default();
            let short = v.open_sell - v.position;
            assert!(
                short <= 10 + 9,
                "round {round}: short exposure {short} (position {}, open {}), limit 10",
                v.position,
                v.open_sell
            );
        }
    }

    /// With `cancel_oldest`, the engine cancels the sender's own resting
    /// orders and keeps sweeping, so the estimate must skip them.
    #[test]
    fn market_estimate_skips_own_orders_that_stp_cancels() {
        let mut b = bridge(RiskConfig {
            max_notional: 320,
            ..RiskConfig::disabled()
        });
        let (d, mut a, e) = (Client::new(1), Client::new(2), Client::new(3));
        b.put(&d, limit(1, Side::Sell, 105, 1));
        b.put(&a, limit(1, Side::Sell, 106, 1));
        b.put(&a, limit(2, Side::Sell, 106, 1));
        b.put(&e, limit(1, Side::Sell, 110, 1));
        b.put(&e, limit(2, Side::Sell, 110, 1));
        b.settle();
        // Counting its own 106s: 105 + 2 x 106 = 317. What it trades:
        // 105 + 2 x 110 = 325.
        b.put(
            &a,
            Request::New {
                client_order_id: 3,
                side: Side::Buy,
                kind: OrderKind::Market,
                qty: Qty(3),
                stp: StpMode::CancelOldest,
            },
        );
        b.settle();
        let first = a
            .reports()
            .into_iter()
            .find(|r| r.client_order_id == 3)
            .map(|r| (r.kind, r.reason));
        assert_eq!(
            first,
            Some((ReportKind::Rejected, Some(Reason::MaxNotional)))
        );
    }

    /// The account's own limit order is sent but its events are not read
    /// yet: the book the estimate walks does not show it, so the estimate
    /// must not take it out of the level it shares with another account.
    #[test]
    fn market_estimate_ignores_own_orders_the_book_does_not_show_yet() {
        let mut b = bridge(RiskConfig {
            max_notional: 150,
            ..RiskConfig::disabled()
        });
        let (mut a, e) = (Client::new(1), Client::new(2));
        b.put(&e, limit(1, Side::Sell, 110, 1));
        b.settle();
        b.put(&a, limit(1, Side::Sell, 110, 1));
        // 1 lot visible at 110, the rest priced there too: 2 x 110 > 150.
        b.put(
            &a,
            Request::New {
                client_order_id: 2,
                side: Side::Buy,
                kind: OrderKind::Market,
                qty: Qty(2),
                stp: StpMode::CancelOldest,
            },
        );
        b.settle();
        let first = a
            .reports()
            .into_iter()
            .find(|r| r.client_order_id == 2)
            .map(|r| (r.kind, r.reason));
        assert_eq!(
            first,
            Some((ReportKind::Rejected, Some(Reason::MaxNotional)))
        );
    }

    fn rejects(client: &mut Client) -> Vec<(u64, Option<Reason>)> {
        client
            .reports()
            .iter()
            .filter(|r| r.kind == ReportKind::Rejected)
            .map(|r| (r.client_order_id, r.reason))
            .collect()
    }

    /// An amend still waiting when the bridge is told to stop is rejected,
    /// never sent: here it would have traded.
    #[test]
    fn waiting_amends_are_never_sent_after_shutdown() {
        let mut b = bridge(RiskConfig::disabled());
        let (mut a, mut bid) = (Client::new(1), Client::new(2));
        b.put(&a, limit(1, Side::Sell, 50, 10));
        b.put(&bid, limit(1, Side::Buy, 40, 1));
        b.settle();
        let id = a.acked();
        bid.reports();
        b.put(&a, amend(id, Some(60), 10));
        b.put(&a, amend(id, Some(40), 10)); // waits; would cross the bid
        b.handle(BridgeMsg::Shutdown);
        b.settle();
        assert_eq!(rejects(&mut a), vec![(1, Some(Reason::ShuttingDown))]);
        let fills = bid.reports().into_iter().filter(|r| r.last_qty > 0).count();
        assert_eq!(fills, 0, "a waiting amend traded after shutdown");
    }

    /// A full queue keeps the order's ids in the reject, and an ended owner
    /// is told so rather than `overloaded`.
    #[test]
    fn a_full_amend_queue_rejects_with_the_order_ids_after_the_owner_check() {
        let mut b = bridge(RiskConfig::disabled());
        let mut a = Client::new(1);
        b.put(&a, limit(7, Side::Sell, 100, 10));
        b.settle();
        let id = a.acked();
        for _ in 0..=MAX_WAITING_AMENDS + 1 {
            b.put(&a, amend(id, None, 10));
        }
        assert_eq!(rejects(&mut a), vec![(7, Some(Reason::Overloaded))]);
        a.owner.ended.cancel();
        b.put(&a, amend(id, None, 10));
        assert_eq!(rejects(&mut a), vec![(7, Some(Reason::ShuttingDown))]);
        b.settle();
    }

    /// `n` new orders of `client`.
    fn place(b: &mut Bridge, client: &mut Client, n: u64) -> Vec<u64> {
        (1..=n)
            .map(|cid| {
                b.put(client, limit(cid, Side::Sell, 100, 10));
                b.settle();
                client.acked()
            })
            .collect()
    }

    /// One amend in flight on each order in `ids`, then `per_order` more on
    /// each, which wait.
    fn queue_amends(b: &mut Bridge, client: &Client, ids: &[u64], per_order: usize) {
        for _ in 0..=per_order {
            for &id in ids {
                b.put(client, amend(id, None, 10));
            }
        }
    }

    #[test]
    fn waiting_amends_are_capped_per_owner_and_in_total() {
        let mut b = bridge(RiskConfig::disabled());
        let mut a = Client::new(1);
        let ids = place(&mut b, &mut a, 5);
        queue_amends(&mut b, &a, &ids, 64);
        let overloaded = rejects(&mut a)
            .iter()
            .filter(|r| r.1 == Some(Reason::Overloaded))
            .count();
        assert_eq!(overloaded, 5 * 64 - MAX_WAITING_PER_OWNER);
        b.settle();

        let mut b = bridge_with(GatewayConfig {
            command_queue: 100,
            risk: RiskConfig::disabled(),
            ..GatewayConfig::default()
        });
        let (mut c, mut d) = (Client::new(1), Client::new(2));
        let (ci, di) = (place(&mut b, &mut c, 1), place(&mut b, &mut d, 1));
        queue_amends(&mut b, &c, &ci, 64);
        queue_amends(&mut b, &d, &di, 64);
        let overloaded = rejects(&mut c).len() + rejects(&mut d).len();
        assert_eq!(overloaded, 2 * 64 - 100);
        b.settle();
    }

    /// A reject never hands one owner another owner's client order id.
    #[test]
    fn a_local_reject_does_not_reveal_another_owners_ids() {
        let mut b = bridge(RiskConfig::disabled());
        let (mut a, mut other) = (Client::new(1), Client::new(2));
        b.put(&other, limit(7, Side::Sell, 100, 10));
        b.settle();
        let id = other.acked();
        a.owner.ended.cancel();
        b.put(&a, amend(id, None, 5));
        b.settle();
        assert_eq!(rejects(&mut a), vec![(0, Some(Reason::ShuttingDown))]);
    }

    /// Released amends not yet sent still count against the waiting caps.
    #[test]
    fn released_amends_count_against_the_waiting_caps_until_sent() {
        let mut b = bridge_with(GatewayConfig {
            command_queue: 4,
            risk: RiskConfig::disabled(),
            ..GatewayConfig::default()
        });
        let mut a = Client::new(1);
        let ids = place(&mut b, &mut a, 4);
        queue_amends(&mut b, &a, &ids, 1); // 4 in flight, 4 waiting
        b.complete(); // the 4 waiting are released, none sent yet
        assert_eq!(b.ready.len(), 4);
        b.put(&a, amend(ids[0], None, 10));
        assert_eq!(rejects(&mut a), vec![(1, Some(Reason::Overloaded))]);
        b.settle();
    }

    /// An amend raising a shown order's quantity: until the book shows the
    /// new quantity, only the old one counts as the account's own there.
    #[test]
    fn market_estimate_ignores_an_amended_quantity_the_book_does_not_show_yet() {
        let mut b = bridge(RiskConfig {
            max_notional: 300,
            ..RiskConfig::disabled()
        });
        let mut a = Client::new(1);
        let others: Vec<Client> = (2..=5).map(Client::new).collect();
        b.put(&a, limit(1, Side::Buy, 110, 1));
        b.put(&others[0], limit(1, Side::Buy, 110, 1));
        for c in &others[1..] {
            b.put(c, limit(1, Side::Buy, 100, 1));
        }
        b.settle();
        let id = a.acked();
        b.put(&a, amend(id, None, 2));
        b.step(); // `Amended`; the level update is not read yet
                  // The book shows 2 lots at 110, one of them the other account's:
                  // 110 + 2 x 100 = 310.
        b.put(
            &a,
            Request::New {
                client_order_id: 9,
                side: Side::Sell,
                kind: OrderKind::Market,
                qty: Qty(3),
                stp: StpMode::CancelOldest,
            },
        );
        b.settle();
        let first = a
            .reports()
            .into_iter()
            .find(|r| r.client_order_id == 9)
            .map(|r| (r.kind, r.reason));
        assert_eq!(
            first,
            Some((ReportKind::Rejected, Some(Reason::MaxNotional)))
        );
    }
}
