//! Tickforge gateway: REST and WebSocket front end of the matching engine.
//!
//! ```text
//! WS/REST tasks --(bounded mpsc)--> bridge thread --[SPSC ring]--> engine thread
//!      ^                               |  ^                              |
//!      | exec reports (per session)    |  +---------[SPSC ring]----------+
//!      +-------------------------------+
//!      ^ market data (broadcast, feed seq) <- L2 mirror (bridge-owned writer)
//! ```
//!
//! See `docs/PROTOCOL.md` for the wire protocol.

pub mod accounts;
pub mod bridge;
pub mod config;
pub mod limits;
pub mod md;
pub mod protocol;
pub mod risk;
mod server;
pub mod sessions;
pub mod stats;
pub mod telemetry;
pub mod ws;

use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{
    DefaultBodyLimit, FromRequest, Path, Query, Request as HttpRequest, State, WebSocketUpgrade,
};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use crate::accounts::{AccountLease, Accounts};
use crate::bridge::{BridgeMsg, Owner, Submission};
pub use crate::config::GatewayConfig;
use crate::config::{origin_matches_host, Request};
pub use crate::limits::ClientIp;
use crate::limits::{IpLimits, RateLimiter};
use crate::md::MarketData;
use crate::protocol::{
    AccountResponse, AmendBody, AmendReq, ErrorCode, ErrorMsg, ExecReport, LatencyLab, NewOrderMsg,
    OrderResponse, Reason, ReportKind, SessionRequest, SessionResponse, StatsResponse,
};
pub use crate::risk::RiskConfig;
use crate::sessions::{CreateError, Ended, RestSessions};
use crate::stats::{CommandKind, Stats};
use crate::ws::{ConnSlot, Encoding};
use tracing::Instrument;

/// State shared by every request handler.
#[derive(Debug, Clone)]
pub struct AppState {
    config: Arc<GatewayConfig>,
    bridge: mpsc::Sender<BridgeMsg>,
    md: Arc<MarketData>,
    stats: Arc<Stats>,
    ip_limits: Arc<IpLimits>,
    origin_reject_logs: Arc<Mutex<RateLimiter>>,
    rest_sessions: Arc<RestSessions>,
    accounts: Arc<Accounts>,
    /// Set when shutdown starts: no new sockets.
    stopping: CancellationToken,
    /// Set once the bridge has drained: sockets flush their reports and close.
    sockets_closing: CancellationToken,
    bridge_thread: Arc<AsyncMutex<Option<JoinHandle<()>>>>,
    owners: Arc<AtomicU64>,
}

impl AppState {
    /// A fresh id for an owner (WebSocket or REST session) or an account.
    fn next_session_id(&self) -> u64 {
        self.owners.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A fresh id for an account. `None` once ids no longer fit the engine's
    /// 32-bit account ids (self-trade prevention tells accounts apart by
    /// them): no further account can be opened until the gateway restarts.
    fn next_account_id(&self) -> Option<u64> {
        Some(self.next_session_id()).filter(|&id| id <= u64::from(u32::MAX))
    }

    /// The account a new session from `ip` trades on: the named account of
    /// `key`, or a fresh ephemeral one.
    fn session_account(
        &self,
        key: Option<&str>,
        ip: std::net::IpAddr,
    ) -> Result<AccountLease, Response> {
        match key {
            Some(key) => self.accounts.bind(key.trim()).ok_or_else(|| {
                error_response(
                    StatusCode::UNAUTHORIZED,
                    ErrorCode::Unauthorized,
                    "unknown or expired account key; POST /accounts first",
                )
            }),
            None => {
                let id = self.next_account_id().ok_or_else(account_ids_exhausted)?;
                self.accounts.ephemeral(id, ip).ok_or_else(account_limit)
            }
        }
    }

    /// Tells the bridge a session ended.
    async fn session_ended(&self, ended: Ended, cancel: bool) {
        if cancel {
            let _ = self.bridge.send(BridgeMsg::OwnerClosed(ended.owner)).await;
        }
        if ended.ephemeral {
            let _ = self
                .bridge
                .send(BridgeMsg::AccountClosed(ended.account))
                .await;
        }
    }

    /// The market-data mirror.
    #[must_use]
    pub fn market_data(&self) -> &MarketData {
        &self.md
    }

    /// Counters and the latency histogram.
    #[must_use]
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Graceful shutdown, idempotent: refuse new sockets, let the bridge finish
    /// every command already sent to the engine (delivering their reports) and
    /// reject queued ones, join it, then close the sockets with 1001.
    pub async fn drain(&self) {
        self.stopping.cancel();
        let mut thread = self.bridge_thread.lock().await;
        if let Some(handle) = thread.take() {
            let _ = self.bridge.send(BridgeMsg::Shutdown).await;
            let joined = tokio::task::spawn_blocking(move || handle.join()).await;
            if !matches!(joined, Ok(Ok(()))) {
                tracing::error!("bridge thread did not stop cleanly");
            }
            tracing::info!("bridge stopped");
        }
        drop(thread);
        self.sockets_closing.cancel();
    }
}

/// A running engine + bridge with its router.
#[derive(Debug)]
pub struct Gateway {
    state: AppState,
    _metrics: telemetry::Metrics,
}

impl Gateway {
    /// Starts the engine thread, the bridge thread, the stats sampler and the
    /// session reaper. Must be called inside a tokio runtime.
    ///
    /// # Errors
    /// If the gateway configuration is invalid or a thread cannot be created.
    pub fn start(config: GatewayConfig) -> io::Result<Self> {
        config
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let md = Arc::new(MarketData::new(config.md_buffer));
        let stats = Arc::new(Stats::new());
        let (bridge_tx, bridge) = bridge::start(&config, md.clone(), stats.clone())?;
        let state = AppState {
            ip_limits: Arc::new(IpLimits::new(&config)),
            origin_reject_logs: Arc::new(Mutex::new(RateLimiter::new(1, 5))),
            rest_sessions: Arc::new(RestSessions::new(
                config.rest_session_idle,
                config.max_rest_sessions,
                config.max_rest_sessions_per_ip,
            )),
            accounts: Arc::new(Accounts::new(
                config.account_idle,
                config.max_accounts_per_ip,
            )),
            config: Arc::new(config),
            bridge: bridge_tx,
            md,
            stats,
            stopping: CancellationToken::new(),
            sockets_closing: CancellationToken::new(),
            bridge_thread: Arc::new(AsyncMutex::new(Some(bridge))),
            owners: Arc::new(AtomicU64::new(0)),
        };
        let sampler = state.stats.clone();
        let stop = state.stopping.clone();
        tokio::spawn(async move { sampler.sample_rate(Duration::from_secs(1), stop).await });
        tokio::spawn(reap(state.clone()));
        tokio::spawn(close_sessions(state.clone()));
        let period = state.config.latency_log_period;
        if !period.is_zero() {
            let stats = state.stats.clone();
            let stop = state.stopping.clone();
            tokio::spawn(telemetry::latency_log(stats, period, stop));
        }
        let metrics = telemetry::register_metrics(&state);
        Ok(Self {
            state,
            _metrics: metrics,
        })
    }

    /// The HTTP/WebSocket routes. Use [`Self::serve`] for TCP admission and
    /// the HTTP header deadline. When embedding the router in another server,
    /// supply `ConnectInfo<SocketAddr>` so the routes can see the peer address.
    pub fn router(&self) -> Router {
        router(self.state.clone())
    }

    /// Serve a bound listener with the gateway's TCP and HTTP limits.
    /// Drains the gateway before returning after `signal` resolves.
    pub async fn serve(
        self,
        listener: tokio::net::TcpListener,
        signal: impl Future<Output = ()> + Send,
    ) {
        server::serve(listener, self.router(), &self.state, signal).await;
        tracing::info!("gateway stopped");
    }

    /// Shared state (for tests and embedding).
    #[must_use]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// See [`AppState::drain`].
    pub async fn shutdown(self) {
        self.state.drain().await;
        tracing::info!("gateway stopped");
    }
}

/// Tells the bridge about every ended REST session, one at a time and in
/// order. A session is forgotten only once its close is delivered, so a
/// `DELETE /session` dropped mid-way, or a bridge queue that stays full,
/// loses no close and piles up nothing beyond the session cap.
async fn close_sessions(state: AppState) {
    loop {
        while let Some((token, ended)) = state.rest_sessions.next_closing() {
            state.session_ended(ended, true).await;
            state.rest_sessions.closed(&token);
        }
        tokio::select! {
            () = state.stopping.cancelled() => return,
            () = state.rest_sessions.closing() => {}
        }
    }
}

/// Expires idle REST sessions (cancelling their orders) and forgets idle IPs.
async fn reap(state: AppState) {
    let period = (state.rest_sessions.idle().min(state.accounts.idle()) / 4)
        .clamp(Duration::from_millis(50), Duration::from_secs(5));
    let mut ticker = tokio::time::interval(period);
    loop {
        tokio::select! {
            () = state.stopping.cancelled() => return,
            _ = ticker.tick() => {}
        }
        state.rest_sessions.expire();
        for account in state.accounts.expire() {
            let _ = state.bridge.send(BridgeMsg::AccountClosed(account)).await;
        }
        state.ip_limits.prune();
    }
}

/// Serves `listener` until `signal` resolves, then shuts down gracefully.
///
/// # Errors
/// If the gateway cannot start.
pub async fn serve<F>(
    listener: tokio::net::TcpListener,
    config: GatewayConfig,
    signal: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    Gateway::start(config)?.serve(listener, signal).await;
    Ok(())
}

#[derive(Debug, Serialize)]
struct Health {
    status: &'static str,
}

async fn health() -> Json<Health> {
    Json(Health { status: "ok" })
}

/// Builds the router over existing state.
pub fn router(state: AppState) -> Router {
    let body_limit = state.config.max_message_bytes;
    let rate_limit = middleware::from_fn_with_state(state.clone(), ip_rate_limit);
    let protected = Router::new()
        .route("/accounts", post(create_account))
        .route("/session", post(create_session).delete(end_session))
        .route("/orders", post(post_order))
        .route("/orders/{id}", delete(delete_order).patch(patch_order))
        .route("/ws", get(ws_json))
        .route("/ws/bin", get(ws_binary))
        .route_layer(rate_limit.clone())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_origin,
        ));
    let limited = Router::new()
        .route("/book", get(get_book))
        .route("/stats", get(get_stats))
        .route("/latency", get(get_latency))
        .route_layer(rate_limit)
        .merge(protected)
        .route_layer(middleware::from_fn(http_span));
    Router::new()
        .route("/health", get(health))
        .merge(limited)
        .layer(DefaultBodyLimit::max(body_limit))
        .with_state(state)
}

async fn enforce_origin(State(state): State<AppState>, req: HttpRequest, next: Next) -> Response {
    let mut origins = req.headers().get_all(header::ORIGIN).into_iter();
    if let Some(origin) = origins.next() {
        let allowed = origins.next().is_none()
            && origin.to_str().is_ok_and(|origin| {
                ((origin.starts_with("http://") || origin.starts_with("https://"))
                    && state
                        .config
                        .allowed_origins
                        .iter()
                        .any(|allowed| allowed == origin))
                    || (matches!(req.uri().path(), "/ws" | "/ws/bin")
                        && websocket_origin_matches_host(origin, req.headers()))
            });
        if !allowed {
            if tracing::enabled!(tracing::Level::INFO)
                && state
                    .origin_reject_logs
                    .try_lock()
                    .is_ok_and(|mut bucket| bucket.allow())
            {
                tracing::info!(?origin, "rejected browser origin");
            }
            return (StatusCode::FORBIDDEN, "origin is not allowed").into_response();
        }
    }
    next.run(req).await
}

fn websocket_origin_matches_host(origin: &str, headers: &HeaderMap) -> bool {
    let mut hosts = headers.get_all(header::HOST).into_iter();
    let Some(host) = hosts.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    hosts.next().is_none() && origin_matches_host(origin, host)
}

/// A trace span per HTTP request (route template, not the raw path).
async fn http_span(req: HttpRequest, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or_else(|| req.uri().path().to_owned(), |p| p.as_str().to_owned());
    let span = tracing::info_span!(
        parent: None,
        "http_request",
        http.request.method = %req.method(),
        http.route = %route,
        http.response.status_code = tracing::field::Empty,
    );
    telemetry::stamp(&span);
    let response = next.run(req).instrument(span.clone()).await;
    span.record("http.response.status_code", response.status().as_u16());
    response
}

/// Per-IP token bucket shared with WebSocket messages.
async fn ip_rate_limit(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    req: HttpRequest,
    next: Next,
) -> Response {
    if state.ip_limits.allow(ip) {
        next.run(req).await
    } else {
        state.stats.reject(Reason::RateLimited);
        error_response(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::RateLimited,
            "request rate limit exceeded for this address",
        )
    }
}

fn error_response(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorMsg {
            code,
            message: message.into(),
        }),
    )
        .into_response()
}

/// The REST owner named by `Authorization: Bearer <token>`.
fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<Owner, Response> {
    let owner = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|token| state.rest_sessions.touch(token.trim()));
    owner
        .map(|(id, account, ended)| Owner {
            id,
            account,
            session: None,
            ended,
        })
        .ok_or_else(|| {
            error_response(
                StatusCode::UNAUTHORIZED,
                ErrorCode::Unauthorized,
                "missing, unknown or expired session token; POST /session first",
            )
        })
}

fn account_limit() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::AccountLimit,
        "account limit reached for this address",
    )
}

fn account_ids_exhausted() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::AccountLimit,
        "account ids exhausted; no new account until the gateway restarts",
    )
}

fn shutting_down() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::ShuttingDown,
        "server is shutting down",
    )
}

async fn create_account(State(state): State<AppState>, ClientIp(ip): ClientIp) -> Response {
    if state.stopping.is_cancelled() {
        return shutting_down();
    }
    let Some(id) = state.next_account_id() else {
        return account_ids_exhausted();
    };
    match state.accounts.create(id, ip) {
        Ok(account_key) => (
            StatusCode::CREATED,
            Json(AccountResponse {
                account_key,
                idle_timeout_s: state.accounts.idle().as_secs(),
            }),
        )
            .into_response(),
        Err(CreateError::Full) => account_limit(),
        Err(CreateError::NoRandomness) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ShuttingDown,
            "no secure randomness available",
        ),
    }
}

/// Applies the existing byte limit and a deadline to REST body extraction.
struct RequestBody(Bytes);

impl FromRequest<AppState> for RequestBody {
    type Rejection = Response;

    async fn from_request(req: HttpRequest, state: &AppState) -> Result<Self, Self::Rejection> {
        match tokio::time::timeout(
            state.config.http_body_timeout,
            Bytes::from_request(req, state),
        )
        .await
        {
            Ok(body) => body.map(Self).map_err(IntoResponse::into_response),
            Err(_) => Err((
                StatusCode::REQUEST_TIMEOUT,
                [(header::CONNECTION, "close")],
                "request body read timed out",
            )
                .into_response()),
        }
    }
}

async fn create_session(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    RequestBody(body): RequestBody,
) -> Response {
    if state.stopping.is_cancelled() {
        return shutting_down();
    }
    let req: SessionRequest = if body.iter().all(u8::is_ascii_whitespace) {
        SessionRequest::default()
    } else {
        match parse_json(&body) {
            Ok(r) => r,
            Err(resp) => return resp,
        }
    };
    if !state.rest_sessions.has_room(ip) {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ConnectionLimit,
            "REST session limit reached",
        );
    }
    let account = match state.session_account(req.account_key.as_deref(), ip) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    match state
        .rest_sessions
        .create(state.next_session_id(), ip, account)
    {
        Ok(token) => (
            StatusCode::CREATED,
            Json(SessionResponse {
                token,
                idle_timeout_s: state.rest_sessions.idle().as_secs(),
            }),
        )
            .into_response(),
        Err(CreateError::Full) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ConnectionLimit,
            "REST session limit reached",
        ),
        Err(CreateError::NoRandomness) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ShuttingDown,
            "no secure randomness available",
        ),
    }
}

async fn end_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let ended = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|token| state.rest_sessions.end(token.trim()));
    // The session's orders are cancelled by `close_sessions`.
    if ended {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error_response(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "unknown session token",
        )
    }
}

fn reports_response(reports: Vec<ExecReport>) -> Response {
    let status = match reports.first() {
        Some(r) if r.kind == ReportKind::Rejected => match r.reason {
            Some(Reason::UnknownOrder) => StatusCode::NOT_FOUND,
            Some(Reason::Overloaded) | Some(Reason::ShuttingDown) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Some(Reason::RateLimited) => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        },
        _ => StatusCode::OK,
    };
    (status, Json(OrderResponse { reports })).into_response()
}

/// Sends a REST request through the bridge and waits for its reports.
async fn rest_round_trip(
    state: &AppState,
    owner: Owner,
    checked: Result<Request, Reason>,
    reject: ExecReport,
) -> Response {
    let request = match checked {
        Ok(r) => r,
        Err(reason) => {
            state.stats.reject(reason);
            return reports_response(vec![ExecReport {
                reason: Some(reason),
                ..reject
            }]);
        }
    };
    let (tx, rx) = oneshot::channel();
    let submission = Submission {
        request,
        owner,
        span: telemetry::order_span(CommandKind::of(&request), true),
        t0: Instant::now(),
        reply: Some(tx),
    };
    if let Err(reason) = ws::submit(&state.bridge, submission) {
        state.stats.reject(reason);
        return reports_response(vec![ExecReport {
            reason: Some(reason),
            ..reject
        }]);
    }
    match tokio::time::timeout(state.config.rest_timeout, rx).await {
        Ok(Ok(reports)) => reports_response(reports),
        Ok(Err(_)) => reports_response(vec![ExecReport {
            reason: Some(Reason::ShuttingDown),
            ..reject
        }]),
        Err(_) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            ErrorCode::ShuttingDown,
            "engine did not answer in time",
        ),
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    serde_json::from_slice(body)
        .map_err(|e| error_response(StatusCode::BAD_REQUEST, ErrorCode::Malformed, e.to_string()))
}

async fn post_order(
    State(state): State<AppState>,
    headers: HeaderMap,
    RequestBody(body): RequestBody,
) -> Response {
    let owner = match authenticate(&state, &headers) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let msg: NewOrderMsg = match parse_json(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let reject = ExecReport::rejected(None, msg.order.client_order_id, Reason::InvalidQty);
    let checked = state.config.validate_new(&msg.order, msg.stp);
    rest_round_trip(&state, owner, checked, reject).await
}

async fn delete_order(
    State(state): State<AppState>,
    Path(order_id): Path<u64>,
    headers: HeaderMap,
) -> Response {
    let owner = match authenticate(&state, &headers) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let reject = ExecReport::rejected(Some(order_id), 0, Reason::UnknownOrder);
    rest_round_trip(&state, owner, Ok(Request::Cancel { order_id }), reject).await
}

async fn patch_order(
    State(state): State<AppState>,
    Path(order_id): Path<u64>,
    headers: HeaderMap,
    RequestBody(body): RequestBody,
) -> Response {
    let owner = match authenticate(&state, &headers) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let body: AmendBody = match parse_json(&body) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let req = AmendReq {
        order_id,
        price: body.price,
        qty: body.qty,
    };
    let reject = ExecReport::rejected(Some(order_id), 0, Reason::InvalidQty);
    rest_round_trip(&state, owner, state.config.validate_amend(&req), reject).await
}

/// Query of `GET /book`.
#[derive(Debug, Deserialize)]
struct BookQuery {
    depth: Option<usize>,
}

/// Default `depth` of `GET /book`; the maximum is `snapshot_max_depth`.
const BOOK_DEFAULT_DEPTH: usize = 20;

async fn get_book(State(state): State<AppState>, Query(q): Query<BookQuery>) -> Response {
    let depth = q
        .depth
        .unwrap_or(BOOK_DEFAULT_DEPTH)
        .min(state.config.snapshot_max_depth);
    Json(state.md.snapshot(depth)).into_response()
}

async fn get_stats(State(state): State<AppState>) -> Json<StatsResponse> {
    let (feed_seq, engine_seq) = state.md.seqs();
    let (latency, latency_window) = state.stats.latency_both();
    Json(StatsResponse {
        commands_total: state.stats.commands_total(),
        orders_per_sec: state.stats.orders_per_sec(),
        latency,
        latency_window,
        latency_window_s: stats::ROLLING_WINDOW.as_secs(),
        feed_seq,
        engine_seq,
        connections: state.stats.connections.load(Ordering::Relaxed),
        md_subscribers: state.stats.md_subscribers.load(Ordering::Relaxed),
        rejects: Reason::ALL
            .into_iter()
            .filter(|r| !r.is_cancel())
            .map(|r| (r.as_str().to_owned(), state.stats.rejects(r)))
            .collect(),
        journal_written_seq: state.stats.journal_written_seq(),
    })
}

/// The latency lab's live data: histograms, percentile ladder, per-second
/// series and ring occupancy.
async fn get_latency(State(state): State<AppState>) -> Json<LatencyLab> {
    let engine = state.config.engine;
    let capacities = (
        engine.inbound_capacity.max(2).next_power_of_two(),
        engine.outbound_capacity.max(2).next_power_of_two(),
    );
    Json(state.stats.lab(capacities))
}

/// Query of `/ws` and `/ws/bin`.
#[derive(Debug, Deserialize)]
struct WsQuery {
    /// Bind the socket to this named account.
    account_key: Option<String>,
}

async fn ws_json(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Query(q): Query<WsQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade_socket(state, ip, q, upgrade, Encoding::Json)
}

async fn ws_binary(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Query(q): Query<WsQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade_socket(state, ip, q, upgrade, Encoding::Binary)
}

fn upgrade_socket(
    state: AppState,
    ip: std::net::IpAddr,
    q: WsQuery,
    upgrade: WebSocketUpgrade,
    enc: Encoding,
) -> Response {
    if state.stopping.is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ShuttingDown,
            "server is shutting down",
        );
    }
    let Some(slot) = ConnSlot::acquire(&state, ip) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ConnectionLimit,
            "connection limit reached",
        );
    };
    let account = match state.session_account(q.account_key.as_deref(), ip) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let hard = state.config.ws_hard_limit_bytes;
    upgrade
        .max_message_size(hard)
        .max_frame_size(hard)
        .on_upgrade(move |socket| ws::serve_socket(socket, state, enc, ip, slot, account))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::{OrderKind, Price, Qty, Side, StpMode};
    use std::net::{IpAddr, Ipv4Addr};

    /// A REST order authenticated just before its session ended reaches the
    /// bridge after `OwnerClosed`: it must not be left resting without an
    /// owner that could cancel it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn order_of_an_ended_rest_session_never_rests() {
        let gateway = Gateway::start(GatewayConfig::default()).unwrap();
        let state = gateway.state().clone();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let account = state.accounts.ephemeral(state.next_session_id(), ip);
        let token = state
            .rest_sessions
            .create(state.next_session_id(), ip, account.unwrap())
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        // `POST /orders` authenticated, then `DELETE /session` ran to the end
        // before the order was queued for the bridge.
        let owner = authenticate(&state, &headers).unwrap();
        let ended = end_session(State(state.clone()), headers).await;
        assert_eq!(ended.status(), StatusCode::NO_CONTENT);
        let request = Request::New {
            client_order_id: 1,
            side: Side::Buy,
            kind: OrderKind::Limit { price: Price(50) },
            qty: Qty(1),
            stp: StpMode::None,
        };
        let reject = ExecReport::rejected(None, 1, Reason::InvalidQty);
        let _ = rest_round_trip(&state, owner, Ok(request), reject).await;
        let deadline = Instant::now() + Duration::from_millis(500);
        let resting = loop {
            let snap = state.market_data().snapshot(usize::MAX);
            let resting: i64 = snap.bids.iter().map(|l| l.qty).sum();
            if resting > 0 || Instant::now() > deadline {
                break resting;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(resting, 0, "an order without a live owner rests");
        gateway.shutdown().await;
    }

    /// Accounts past `u32::MAX` could not trade (engine account ids are
    /// 32-bit): they are not created at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_account_is_created_past_the_engine_id_range() {
        let gateway = Gateway::start(GatewayConfig::default()).unwrap();
        let state = gateway.state().clone();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        state.owners.store(u64::from(u32::MAX), Ordering::Relaxed);
        let named = create_account(State(state.clone()), ClientIp(ip)).await;
        assert_eq!(named.status(), StatusCode::SERVICE_UNAVAILABLE);
        let session = create_session(
            State(state.clone()),
            ClientIp(ip),
            RequestBody(Bytes::new()),
        )
        .await;
        assert_eq!(session.status(), StatusCode::SERVICE_UNAVAILABLE);
        gateway.shutdown().await;
    }

    /// `DELETE /session` dropped while it waits for room in the bridge's
    /// queue: the owner's orders must still be cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_session_delete_still_closes_the_owner() {
        let gateway = Gateway::start(GatewayConfig::default()).unwrap();
        let mut state = gateway.state().clone();
        let (tx, mut rx) = mpsc::channel(1);
        state.bridge = tx;
        state.bridge.try_send(BridgeMsg::AccountClosed(0)).unwrap(); // full
        state.rest_sessions = Arc::new(RestSessions::new(Duration::from_secs(60), 8, 8));
        tokio::spawn(close_sessions(state.clone()));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let account = state.accounts.ephemeral(state.next_session_id(), ip);
        let owner = state.next_session_id();
        let token = state
            .rest_sessions
            .create(owner, ip, account.unwrap())
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let delete = end_session(State(state.clone()), headers);
        let _ = tokio::time::timeout(Duration::from_millis(50), delete).await;
        let mut closed = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !closed && Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                Ok(Some(BridgeMsg::OwnerClosed(id))) => closed = id == owner,
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => break,
            }
        }
        assert!(closed, "OwnerClosed was lost with the request");
        gateway.shutdown().await;
    }

    /// While the bridge cannot take their close notices, ended REST sessions
    /// keep counting against the session cap: nothing piles up without bound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn undelivered_session_closes_stay_within_the_session_cap() {
        let gateway = Gateway::start(GatewayConfig::default()).unwrap();
        let mut state = gateway.state().clone();
        let (tx, _rx) = mpsc::channel(1);
        state.bridge = tx;
        state.bridge.try_send(BridgeMsg::AccountClosed(0)).unwrap(); // full
        state.rest_sessions = Arc::new(RestSessions::new(Duration::from_secs(60), 2, 64));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut created = 0;
        for _ in 0..3 {
            let Ok(account) = state
                .accounts
                .ephemeral(state.next_session_id(), ip)
                .ok_or(())
            else {
                break;
            };
            let Ok(token) = state
                .rest_sessions
                .create(state.next_session_id(), ip, account)
            else {
                break;
            };
            created += 1;
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            let delete = end_session(State(state.clone()), headers);
            let _ = tokio::time::timeout(Duration::from_millis(20), delete).await;
        }
        assert_eq!(created, 2, "sessions opened while closes were stuck");
        gateway.shutdown().await;
    }
}
