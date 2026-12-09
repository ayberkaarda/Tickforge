//! WebSocket connections: order entry, execution reports and market data.
//!
//! One task per socket multiplexes the client's messages, its execution
//! reports, its market-data stream, the conflation timer, the heartbeat and
//! deferred snapshots. A bad message gets an error reply and the socket stays
//! open. The socket is closed on: protocol-level failures (frames over the hard
//! limit), a write that does not finish within `write_timeout`, a report
//! backlog that is not drained (1008), sustained rate overruns (1008), silence
//! beyond `idle_timeout`, or shutdown (1001, after the bridge delivers reports).
//!
//! When the socket ends, its live orders are cancelled
//! (`cancel_on_disconnect`).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use engine::Side;
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Interval, MissedTickBehavior};

use crate::accounts::AccountLease;
use crate::bridge::{BridgeMsg, Owner, Session, Submission};
use crate::config::Request;
use crate::limits::RateLimiter;
use crate::md::MdEvent;
use crate::protocol::{
    BinClientMsg, BinServerMsg, ClientMsg, ConflatedMsg, ErrorCode, ErrorMsg, ExecReport,
    LevelUpdate, NewOrderMsg, Reason, ServerMsg, SubscribeReq, TradeMsg,
};
use crate::sessions::Ended;
use crate::stats::CommandKind;
use crate::{telemetry, AppState};
use tracing::Instrument;

const MIN_READ_PAUSE: Duration = Duration::from_millis(10);
const RATE_RECOVERY: Duration = Duration::from_secs(1);
const MAX_RATE_OVERRUNS: u8 = 4;

/// Wire encoding of a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// Text frames with JSON; everything incl. market data.
    Json,
    /// Binary frames with postcard; order entry and reports only.
    Binary,
}

/// A WebSocket connection slot (global and per-IP), released on drop.
#[derive(Debug)]
pub(crate) struct ConnSlot {
    state: AppState,
    ip: IpAddr,
}

impl ConnSlot {
    pub(crate) fn acquire(state: &AppState, ip: IpAddr) -> Option<Self> {
        let cap = state.config.max_connections;
        state
            .stats
            .connections
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < cap).then_some(n + 1)
            })
            .ok()?;
        if !state.ip_limits.acquire_conn(ip) {
            state.stats.connections.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self {
            state: state.clone(),
            ip,
        })
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.state.stats.connections.fetch_sub(1, Ordering::AcqRel);
        self.state.ip_limits.release_conn(self.ip);
    }
}

/// A market-data subscriber slot, released on drop.
#[derive(Debug)]
struct MdSlot {
    state: AppState,
    ip: IpAddr,
}

impl MdSlot {
    fn acquire(state: &AppState, ip: IpAddr) -> Option<Self> {
        if !state
            .ip_limits
            .acquire_md(ip, state.config.max_md_subscribers_per_ip)
        {
            return None;
        }
        let cap = state.config.max_md_subscribers;
        if state
            .stats
            .md_subscribers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < cap).then_some(n + 1)
            })
            .is_err()
        {
            state.ip_limits.release_md(ip);
            return None;
        }
        Some(Self {
            state: state.clone(),
            ip,
        })
    }
}

impl Drop for MdSlot {
    fn drop(&mut self) {
        self.state.ip_limits.release_md(self.ip);
        self.state
            .stats
            .md_subscribers
            .fetch_sub(1, Ordering::AcqRel);
    }
}

/// Per-subscription conflation buffer.
#[derive(Debug)]
struct Conflator {
    from_seq: Option<u64>,
    seq: u64,
    engine_seq: u64,
    levels: BTreeMap<(u8, i64), i64>,
    trades: Vec<TradeMsg>,
    trades_omitted: u64,
    trade_cap: usize,
}

impl Conflator {
    fn new(trade_cap: usize) -> Self {
        Self {
            from_seq: None,
            seq: 0,
            engine_seq: 0,
            levels: BTreeMap::new(),
            trades: Vec::new(),
            trades_omitted: 0,
            trade_cap,
        }
    }

    fn reset(&mut self) {
        self.from_seq = None;
        self.levels.clear();
        self.trades.clear();
        self.trades_omitted = 0;
    }

    fn push(&mut self, event: MdEvent) {
        self.from_seq.get_or_insert(event.seq());
        self.seq = event.seq();
        match event {
            MdEvent::Delta(d) => {
                self.engine_seq = d.engine_seq;
                let side = u8::from(d.side == Side::Sell);
                self.levels.insert((side, d.price), d.qty);
            }
            MdEvent::Trade(t) => {
                self.engine_seq = t.engine_seq;
                if self.trades.len() < self.trade_cap {
                    self.trades.push(t);
                } else {
                    self.trades_omitted += 1;
                }
            }
        }
    }

    fn take(&mut self) -> Option<ConflatedMsg> {
        let from_seq = self.from_seq?;
        let levels = self
            .levels
            .iter()
            .map(|(&(side, price), &qty)| LevelUpdate {
                side: if side == 0 { Side::Buy } else { Side::Sell },
                price,
                qty,
            })
            .collect();
        let msg = ConflatedMsg {
            from_seq,
            seq: self.seq,
            engine_seq: self.engine_seq,
            levels,
            trades: std::mem::take(&mut self.trades),
            trades_omitted: self.trades_omitted,
        };
        self.reset();
        Some(msg)
    }
}

/// Market-data subscription state of one socket.
#[derive(Debug)]
struct Subscription {
    rx: broadcast::Receiver<MdEvent>,
    conflate: Option<(Conflator, Interval)>,
    slot: MdSlot,
}

enum Wake {
    Shutdown,
    Kill,
    Report(ExecReport),
    Incoming(Option<Result<Message, axum::Error>>),
    Md(Result<MdEvent, broadcast::error::RecvError>),
    Flush,
    Heartbeat,
    ReadDue,
    SnapshotDue,
}

/// Next market-data event or conflation tick; never resolves without a subscription.
async fn next_feed(sub: Option<&mut Subscription>) -> Wake {
    let Some(s) = sub else {
        return std::future::pending().await;
    };
    match s.conflate.as_mut() {
        None => Wake::Md(s.rx.recv().await),
        Some((_, timer)) => tokio::select! {
            r = s.rx.recv() => Wake::Md(r),
            _ = timer.tick() => Wake::Flush,
        },
    }
}

async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

struct Conn {
    state: AppState,
    enc: Encoding,
    ip: IpAddr,
    session: Arc<Session>,
    /// The account this socket trades on; released when the socket ends.
    account: AccountLease,
    limiter: RateLimiter,
    ws_bytes: RateLimiter,
    /// When to resume reads and the payload size that caused the pause.
    read_due: Option<(Instant, usize)>,
    rate_recovery: Option<Instant>,
    rate_overruns: u8,
    snapshots: RateLimiter,
    /// A coalesced snapshot request waiting for the snapshot bucket.
    snapshot_due: Option<Instant>,
}

/// Serves one upgraded socket until it closes, inside a `ws_session` trace
/// span. `slot` holds its connection slot.
pub(crate) async fn serve_socket(
    socket: WebSocket,
    state: AppState,
    enc: Encoding,
    ip: IpAddr,
    slot: ConnSlot,
    account: AccountLease,
) {
    let span = tracing::info_span!(
        parent: None,
        "ws_session",
        session = tracing::field::Empty,
        encoding = ?enc,
    );
    telemetry::stamp(&span);
    serve_socket_inner(socket, state, enc, ip, slot, account)
        .instrument(span)
        .await;
}

async fn serve_socket_inner(
    mut socket: WebSocket,
    state: AppState,
    enc: Encoding,
    ip: IpAddr,
    _slot: ConnSlot,
    account: AccountLease,
) {
    let config = state.config.clone();
    let (session, mut reports) = Session::new(
        state.next_session_id(),
        config.session_queue,
        config.report_grace,
    );
    tracing::Span::current().record("session", session.id);
    let closing = state.sockets_closing.clone();
    let kill = session.kill.clone();
    let mut conn = Conn {
        limiter: RateLimiter::new(config.rate_per_sec, config.rate_burst),
        ws_bytes: RateLimiter::new(config.ws_bytes_per_sec, config.ws_byte_burst),
        read_due: None,
        rate_recovery: None,
        rate_overruns: 0,
        snapshots: RateLimiter::new(config.snapshot_rate_per_sec, config.snapshot_burst),
        snapshot_due: None,
        state,
        enc,
        ip,
        session,
        account,
    };
    let mut sub: Option<Subscription> = None;
    let mut last_seen = Instant::now();
    let period = config.ping_interval.max(Duration::from_millis(10));
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tracing::debug!(session = conn.session.id, ?enc, %ip, "socket open");

    loop {
        let wake = tokio::select! {
            biased;
            () = closing.cancelled() => Wake::Shutdown,
            () = kill.cancelled() => Wake::Kill,
            Some(r) = reports.recv() => Wake::Report(r),
            m = socket.recv(), if conn.read_due.is_none() => Wake::Incoming(m),
            _ = heartbeat.tick() => Wake::Heartbeat,
            () = sleep_until(conn.read_due.map(|(due, _)| due)) => Wake::ReadDue,
            () = sleep_until(conn.snapshot_due) => Wake::SnapshotDue,
            w = next_feed(sub.as_mut()) => w,
        };
        match wake {
            Wake::Shutdown => {
                // The bridge has stopped: every report it will ever send is
                // already queued. Deliver them, then say goodbye.
                while let Ok(r) = reports.try_recv() {
                    conn.session.taken();
                    if !conn.send(&mut socket, ServerMsg::ExecReport(r)).await {
                        break;
                    }
                }
                conn.close(&mut socket, 1001, "server shutting down").await;
                break;
            }
            Wake::Kill => {
                conn.close(&mut socket, 1008, "execution reports not read")
                    .await;
                break;
            }
            Wake::Report(r) => {
                conn.session.taken();
                if !conn.send(&mut socket, ServerMsg::ExecReport(r)).await {
                    break;
                }
            }
            Wake::Incoming(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => break,
            Wake::Incoming(Some(Ok(msg))) => {
                last_seen = Instant::now();
                if !conn.on_message(&mut socket, msg, &mut sub).await {
                    break;
                }
            }
            Wake::Heartbeat => {
                if last_seen.elapsed() > config.idle_timeout {
                    conn.close(&mut socket, 1001, "idle timeout").await;
                    break;
                }
                if conn.session.stalled() {
                    conn.close(&mut socket, 1008, "execution reports not read")
                        .await;
                    break;
                }
                if !conn
                    .write(&mut socket, Message::Ping(Default::default()))
                    .await
                {
                    break;
                }
            }
            Wake::SnapshotDue => {
                conn.snapshot_due = None;
                if !conn.snapshot(&mut socket, &mut sub).await {
                    break;
                }
            }
            Wake::ReadDue => {
                let (_, bytes) = conn.read_due.expect("read timer armed");
                // Other sockets or REST requests may have spent shared tokens
                // while we slept. Check again before polling the socket.
                match conn.read_wait(bytes) {
                    Some(wait) if wait.is_zero() => conn.read_due = None,
                    Some(wait) => conn.pause_reads(wait, bytes),
                    None => {
                        conn.close(&mut socket, 1008, "WebSocket rate limit exceeded")
                            .await;
                        break;
                    }
                }
            }
            Wake::Md(Ok(event)) => {
                let conflator = sub
                    .as_mut()
                    .and_then(|s| s.conflate.as_mut())
                    .map(|(c, _)| c);
                if let Some(c) = conflator {
                    c.push(event);
                } else if !conn.send(&mut socket, event.to_server_msg()).await {
                    break;
                }
            }
            Wake::Md(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                // Raw subscribers see the gap in `seq`. A conflated batch
                // must not span it, so drop it; the next batch's `from_seq`
                // then shows the gap.
                tracing::debug!(session = conn.session.id, skipped, "subscriber lagged");
                if let Some((c, _)) = sub.as_mut().and_then(|s| s.conflate.as_mut()) {
                    c.reset();
                }
            }
            Wake::Md(Err(broadcast::error::RecvError::Closed)) => sub = None,
            Wake::Flush => {
                let msg = sub
                    .as_mut()
                    .and_then(|s| s.conflate.as_mut())
                    .and_then(|(c, _)| c.take());
                if let Some(msg) = msg {
                    if !conn.send(&mut socket, ServerMsg::Conflated(msg)).await {
                        break;
                    }
                }
            }
        }
    }
    drop(sub);
    drop(socket);
    conn.session.ended.cancel();
    if !conn.state.sockets_closing.is_cancelled() {
        let ended = Ended {
            owner: conn.session.id,
            account: conn.account.id,
            ephemeral: conn.account.is_ephemeral(),
        };
        let cancel = conn.state.config.cancel_on_disconnect;
        conn.state.session_ended(ended, cancel).await;
    }
    tracing::debug!(session = conn.session.id, "socket closed");
}

impl Conn {
    fn allow_message(&mut self, bytes: usize) -> bool {
        if !self.limiter.allow() {
            return false;
        }
        if self.ws_bytes.allow_cost(bytes) {
            if self.state.ip_limits.allow_ws(self.ip, bytes) {
                return true;
            }
            self.ws_bytes.refund(bytes);
        }
        self.limiter.refund(1);
        false
    }

    fn read_wait(&mut self, bytes: usize) -> Option<Duration> {
        let local = self
            .limiter
            .wait_for(1)?
            .max(self.ws_bytes.wait_for(bytes)?);
        let shared = self.state.ip_limits.wait_for_ws(self.ip, bytes)?;
        Some(local.max(shared))
    }

    fn pause_reads(&mut self, wait: Duration, bytes: usize) {
        let due = Instant::now() + wait.max(MIN_READ_PAUSE);
        self.read_due = Some((due, bytes));
        self.rate_recovery = Some(due + RATE_RECOVERY);
    }

    async fn rate_overrun(&mut self, socket: &mut WebSocket, bytes: usize) -> bool {
        self.state.stats.reject(Reason::RateLimited);
        let now = Instant::now();
        if self.rate_recovery.is_none_or(|until| now >= until) {
            self.rate_overruns = 0;
        }
        self.rate_overruns += 1;
        let message = "WebSocket rate limit exceeded";
        if self.rate_overruns == 1 && !self.error(socket, ErrorCode::RateLimited, message).await {
            return false;
        }
        if let Some(wait) = self
            .read_wait(bytes)
            .filter(|_| self.rate_overruns < MAX_RATE_OVERRUNS)
        {
            self.pause_reads(wait, bytes);
            return true;
        }
        self.close(socket, 1008, message).await;
        false
    }

    fn owner(&self) -> Owner {
        Owner {
            id: self.session.id,
            account: self.account.id,
            session: Some(self.session.clone()),
            ended: self.session.ended.clone(),
        }
    }

    /// One frame, bounded by `write_timeout` and abandoned if the session is
    /// killed. False when the socket must be dropped.
    async fn write(&self, socket: &mut WebSocket, frame: Message) -> bool {
        let timeout = self.state.config.write_timeout;
        let ok = tokio::select! {
            biased;
            () = self.session.kill.cancelled() => false,
            r = tokio::time::timeout(timeout, socket.send(frame)) => matches!(r, Ok(Ok(()))),
        };
        if ok {
            self.session.progressed();
        }
        ok
    }

    async fn close(&self, socket: &mut WebSocket, code: u16, reason: &'static str) {
        let frame = Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }));
        let _ = tokio::time::timeout(self.state.config.write_timeout, socket.send(frame)).await;
    }

    /// Encodes and sends; false when the socket is gone.
    async fn send(&self, socket: &mut WebSocket, msg: ServerMsg) -> bool {
        let frame = match self.enc {
            Encoding::Json => match serde_json::to_string(&msg) {
                Ok(text) => Message::Text(text.into()),
                Err(_) => return true,
            },
            Encoding::Binary => {
                let bin = match msg {
                    ServerMsg::ExecReport(r) => BinServerMsg::ExecReport(r),
                    ServerMsg::Error(e) => BinServerMsg::Error(e),
                    ServerMsg::Pong => BinServerMsg::Pong,
                    _ => return true,
                };
                match postcard::to_allocvec(&bin) {
                    Ok(bytes) => Message::Binary(bytes.into()),
                    Err(_) => return true,
                }
            }
        };
        self.write(socket, frame).await
    }

    async fn error(
        &self,
        socket: &mut WebSocket,
        code: ErrorCode,
        message: impl Into<String>,
    ) -> bool {
        self.send(
            socket,
            ServerMsg::Error(ErrorMsg {
                code,
                message: message.into(),
            }),
        )
        .await
    }

    async fn on_message(
        &mut self,
        socket: &mut WebSocket,
        msg: Message,
        sub: &mut Option<Subscription>,
    ) -> bool {
        let len = match &msg {
            Message::Text(t) => t.len(),
            Message::Binary(b) | Message::Ping(b) | Message::Pong(b) => b.len(),
            Message::Close(_) => return true,
        };
        if !self.allow_message(len) {
            return self.rate_overrun(socket, len).await;
        }
        // The WebSocket layer handles the Ping response. Pong only refreshes liveness.
        if matches!(msg, Message::Ping(_) | Message::Pong(_)) {
            return true;
        }
        if len > self.state.config.max_message_bytes {
            return self
                .error(
                    socket,
                    ErrorCode::TooLarge,
                    format!(
                        "message of {len} bytes exceeds the {} byte limit",
                        self.state.config.max_message_bytes
                    ),
                )
                .await;
        }
        let is_text = matches!(msg, Message::Text(_));
        let parsed: Result<ClientMsg, String> = match (self.enc, msg) {
            (Encoding::Json, Message::Text(text)) => {
                serde_json::from_str::<ClientMsg>(&text).map_err(|e| e.to_string())
            }
            (Encoding::Binary, Message::Binary(bytes)) => {
                postcard::from_bytes::<BinClientMsg>(&bytes)
                    .map(|m| match m {
                        BinClientMsg::NewOrder(r) => ClientMsg::NewOrder(r.into()),
                        BinClientMsg::NewOrderStp(order, stp) => ClientMsg::NewOrder(NewOrderMsg {
                            order,
                            stp: Some(stp),
                        }),
                        BinClientMsg::Cancel(r) => ClientMsg::Cancel(r),
                        BinClientMsg::Amend(r) => ClientMsg::Amend(r),
                        BinClientMsg::Ping => ClientMsg::Ping,
                    })
                    .map_err(|e| e.to_string())
            }
            _ => {
                let expected = if is_text { "binary" } else { "text" };
                return self
                    .error(
                        socket,
                        ErrorCode::Unsupported,
                        format!("this endpoint expects {expected} frames"),
                    )
                    .await;
            }
        };
        let msg = match parsed {
            Ok(m) => m,
            Err(e) => return self.error(socket, ErrorCode::Malformed, e).await,
        };
        match msg {
            ClientMsg::NewOrder(NewOrderMsg { order, stp }) => {
                let checked = self.state.config.validate_new(&order, stp);
                self.order(socket, checked, Some(order.client_order_id), None)
                    .await
            }
            ClientMsg::Cancel(req) => {
                let request = Ok(Request::Cancel {
                    order_id: req.order_id,
                });
                self.order(socket, request, None, Some(req.order_id)).await
            }
            ClientMsg::Amend(req) => {
                let checked = self.state.config.validate_amend(&req);
                self.order(socket, checked, None, Some(req.order_id)).await
            }
            ClientMsg::Subscribe(req) => self.subscribe(socket, req, sub).await,
            ClientMsg::Unsubscribe => {
                *sub = None;
                self.send(socket, ServerMsg::Unsubscribed).await
            }
            ClientMsg::Snapshot => {
                if self.enc != Encoding::Json {
                    return self
                        .error(socket, ErrorCode::Unsupported, "market data is JSON only")
                        .await;
                }
                if self.snapshot_due.is_some() {
                    return true; // coalesced with the one already waiting
                }
                let wait = self.snapshots.wait_time();
                if wait.is_zero() {
                    self.snapshot(socket, sub).await
                } else {
                    self.snapshot_due = Some(Instant::now() + wait);
                    true
                }
            }
            ClientMsg::Ping => self.send(socket, ServerMsg::Pong).await,
        }
    }

    /// Sends a snapshot now (taking a snapshot token if one is available,
    /// rescheduling otherwise). On a subscribed socket the stream restarts
    /// right after it.
    async fn snapshot(&mut self, socket: &mut WebSocket, sub: &mut Option<Subscription>) -> bool {
        if !self.snapshots.allow() {
            self.snapshot_due = Some(Instant::now() + self.snapshots.wait_time());
            return true;
        }
        let depth = self.state.config.snapshot_max_depth;
        let snap = match sub.as_mut() {
            Some(s) => {
                let (rx, snap) = self.state.md.subscribe(depth);
                s.rx = rx;
                if let Some((c, _)) = s.conflate.as_mut() {
                    c.reset();
                }
                snap
            }
            None => self.state.md.snapshot(depth),
        };
        self.send(socket, ServerMsg::Snapshot(snap)).await
    }

    async fn order(
        &mut self,
        socket: &mut WebSocket,
        checked: Result<Request, Reason>,
        client_order_id: Option<u64>,
        order_id: Option<u64>,
    ) -> bool {
        let request = match checked {
            Ok(r) => r,
            Err(reason) => {
                self.state.stats.reject(reason);
                let report = ExecReport::rejected(order_id, client_order_id.unwrap_or(0), reason);
                return self.send(socket, ServerMsg::ExecReport(report)).await;
            }
        };
        let submission = Submission {
            request,
            owner: self.owner(),
            span: telemetry::order_span(CommandKind::of(&request), false),
            t0: Instant::now(),
            reply: None,
        };
        match submit(&self.state.bridge, submission) {
            Ok(()) => true,
            Err(reason) => {
                self.state.stats.reject(reason);
                let report = ExecReport::rejected(order_id, client_order_id.unwrap_or(0), reason);
                self.send(socket, ServerMsg::ExecReport(report)).await
            }
        }
    }

    async fn subscribe(
        &mut self,
        socket: &mut WebSocket,
        req: SubscribeReq,
        sub: &mut Option<Subscription>,
    ) -> bool {
        if self.enc != Encoding::Json {
            return self
                .error(socket, ErrorCode::Unsupported, "market data is JSON only")
                .await;
        }
        if !self.snapshots.allow() {
            return self
                .error(
                    socket,
                    ErrorCode::RateLimited,
                    "snapshot rate limit exceeded",
                )
                .await;
        }
        let slot = match sub.take() {
            Some(old) => old.slot,
            None => match MdSlot::acquire(&self.state, self.ip) {
                Some(slot) => slot,
                None => {
                    return self
                        .error(
                            socket,
                            ErrorCode::SubscriptionLimit,
                            "market-data subscriber limit reached",
                        )
                        .await
                }
            },
        };
        let (lo, hi) = self.state.config.conflate_ms_range;
        let conflate = req.conflate_ms.map(|ms| {
            let mut timer = tokio::time::interval(Duration::from_millis(ms.clamp(lo, hi)));
            timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
            (Conflator::new(self.state.config.conflated_trade_cap), timer)
        });
        let (rx, snap) = self
            .state
            .md
            .subscribe(self.state.config.snapshot_max_depth);
        *sub = Some(Subscription { rx, conflate, slot });
        self.send(socket, ServerMsg::Snapshot(snap)).await
    }
}

/// Queues a submission for the bridge without waiting.
pub(crate) fn submit(
    bridge: &mpsc::Sender<BridgeMsg>,
    submission: Submission,
) -> Result<(), Reason> {
    bridge
        .try_send(BridgeMsg::Submit(submission))
        .map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => Reason::Overloaded,
            mpsc::error::TrySendError::Closed(_) => Reason::ShuttingDown,
        })
}
