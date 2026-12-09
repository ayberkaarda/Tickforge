//! The loop every trading bot runs: connect to `/ws/bin`, feed execution
//! reports and timer ticks to a strategy, send what it asks for, reconnect
//! with backoff when the gateway goes away.

use std::sync::Arc;

use gateway::protocol::{BinClientMsg, BinServerMsg, ErrorMsg, ExecReport, Reason, ReportKind};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::account::Account;
use crate::conn::{ConnError, Reconnect};
use crate::rng::Rng;

/// A trading strategy driven by [`drive`]. All methods are synchronous; the
/// strategy pushes the messages it wants sent into `out`.
pub trait Strategy: Send {
    /// A new connection is up; the server cancelled every order of the previous
    /// one (cancel-on-disconnect), so forget them.
    fn on_connect(&mut self, now: Instant);
    /// When [`Strategy::on_timer`] should run next.
    fn next_wake(&self) -> Instant;
    fn on_timer(&mut self, now: Instant, out: &mut Vec<BinClientMsg>);
    fn on_report(&mut self, report: &ExecReport, now: Instant, out: &mut Vec<BinClientMsg>);
    /// An error reply (e.g. `rate_limited`): back off.
    fn on_error(&mut self, error: &ErrorMsg, now: Instant);
}

/// Books fills and rejects of `report` into `account`.
pub fn book_report(account: &Account, report: &ExecReport) {
    match report.kind {
        ReportKind::Fill | ReportKind::PartialFill => {
            if let (Some(side), Some(price)) = (report.side, report.price) {
                account.lock().on_fill(side, price, report.last_qty);
            }
        }
        ReportKind::Rejected => {
            let mut s = account.lock();
            s.rejects += 1;
            if let Some(reason) = report.reason {
                *s.rejects_by_reason.entry(reason_name(reason)).or_default() += 1;
            }
            drop(s);
            tracing::debug!(bot = %account.name, reason = ?report.reason, order_id = ?report.order_id, "request rejected");
        }
        ReportKind::Cancelled if report.reason == Some(Reason::SelfTrade) => {
            *account
                .lock()
                .rejects_by_reason
                .entry(reason_name(Reason::SelfTrade))
                .or_default() += 1;
        }
        _ => {}
    }
}

/// The wire name of a reason (`price_band`, `self_trade`, ...).
#[must_use]
pub fn reason_name(reason: Reason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{reason:?}"))
}

/// Runs `strategy` until `shutdown`. Closing the socket on shutdown lets the
/// gateway cancel the bot's resting orders.
///
/// Once `quiet` fires the bot stops trading but keeps reading: timers no
/// longer run and only cancels are sent, so no new trade can start, while the
/// reports of trades already in flight still arrive and are booked. Without
/// this phase a bot that closes early has its resting orders filled by the
/// others before the gateway cancels them, and those fill reports are lost.
pub async fn drive<S: Strategy>(
    mut strategy: S,
    base_url: String,
    account: Arc<Account>,
    quiet: CancellationToken,
    shutdown: CancellationToken,
    mut rng: Rng,
) {
    let mut out = Vec::with_capacity(64);
    let mut reconnect = Reconnect::default();
    // One named account per bot, re-bound on every reconnect so risk limits,
    // position and self-trade prevention follow the bot, not the socket.
    let mut account_key: Option<String> = None;
    loop {
        let Some(mut conn) = reconnect
            .connect_bound(
                &base_url,
                "/ws/bin",
                &mut account_key,
                &account.name,
                &shutdown,
                &mut rng,
            )
            .await
        else {
            break;
        };
        account.set_connected(true);
        strategy.on_connect(Instant::now());
        out.clear();
        let end: Result<(), ConnError> = async {
            loop {
                let wake = strategy.next_wake();
                let timer = async {
                    if quiet.is_cancelled() {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep_until(wake).await;
                };
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return Ok(()),
                    msg = conn.recv_bin() => {
                        let msg = msg?;
                        account.lock().received += 1;
                        match msg {
                            BinServerMsg::ExecReport(r) => {
                                book_report(&account, &r);
                                strategy.on_report(&r, Instant::now(), &mut out);
                            }
                            BinServerMsg::Error(e) => {
                                account.lock().rejects += 1;
                                tracing::debug!(bot = %account.name, code = ?e.code, message = %e.message, "gateway error");
                                strategy.on_error(&e, Instant::now());
                            }
                            BinServerMsg::Pong => {}
                        }
                    },
                    () = quiet.cancelled(), if !quiet.is_cancelled() => {}
                    () = timer => strategy.on_timer(Instant::now(), &mut out),
                }
                if quiet.is_cancelled() {
                    out.retain(|m| matches!(m, BinClientMsg::Cancel(_)));
                }
                if !out.is_empty() {
                    conn.send_bin(&out).await?;
                    account.lock().sent += out.len() as u64;
                    out.clear();
                }
            }
        }
        .await;
        match end {
            Ok(()) => {
                account.set_connected(false);
                conn.close().await;
                break;
            }
            Err(e) => {
                account.record_disconnect();
                tracing::warn!(bot = %account.name, error = %e, "connection lost, reconnecting");
            }
        }
    }
}

/// Token bucket that keeps a bot under its message budget.
#[derive(Debug, Clone)]
pub struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Bucket {
    #[must_use]
    pub fn new(rate: f64, burst: f64, now: Instant) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        self.last = now;
    }

    pub fn try_take(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Fraction of the burst currently available.
    pub fn fill_ratio(&mut self, now: Instant) -> f64 {
        self.refill(now);
        self.tokens / self.burst
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rejects_and_self_trade_cancels_are_counted_by_reason() {
        use crate::account::BotKind;
        let acc = Account::new("b".into(), BotKind::Maker);
        let mut r = ExecReport::rejected(None, 1, Reason::PriceBand);
        book_report(&acc, &r);
        book_report(&acc, &r);
        r.reason = Some(Reason::PositionLimit);
        book_report(&acc, &r);
        r.kind = ReportKind::Cancelled;
        r.reason = Some(Reason::SelfTrade);
        book_report(&acc, &r);
        let s = acc.snapshot();
        assert_eq!(s.rejects, 3);
        assert_eq!(s.rejects_by_reason.get("price_band"), Some(&2));
        assert_eq!(s.rejects_by_reason.get("position_limit"), Some(&1));
        assert_eq!(s.rejects_by_reason.get("self_trade"), Some(&1));
    }

    #[test]
    fn bucket_limits_burst_and_refills_at_rate() {
        let t0 = Instant::now();
        let mut b = Bucket::new(10.0, 5.0, t0);
        assert_eq!((0..20).filter(|_| b.try_take(t0)).count(), 5);
        let t1 = t0 + Duration::from_millis(300);
        assert_eq!((0..20).filter(|_| b.try_take(t1)).count(), 3);
        let t2 = t1 + Duration::from_secs(10);
        assert!((b.fill_ratio(t2) - 1.0).abs() < 1e-9);
    }
}
