//! The loop every trading bot runs: connect to `/ws/bin`, feed execution
//! reports and timer ticks to a strategy, send what it asks for, reconnect
//! with backoff when the gateway goes away.

use std::sync::Arc;
use std::time::Duration;

use gateway::protocol::{BinClientMsg, BinServerMsg, ErrorMsg, ExecReport, ReportKind};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::account::Account;
use crate::conn::{connect_with_backoff, ConnError};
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
        ReportKind::Rejected => account.lock().rejects += 1,
        _ => {}
    }
}

/// Runs `strategy` until `shutdown`. Closing the socket on shutdown lets the
/// gateway cancel the bot's resting orders.
pub async fn drive<S: Strategy>(
    mut strategy: S,
    base_url: String,
    account: Arc<Account>,
    shutdown: CancellationToken,
    mut rng: Rng,
) {
    let url = format!("{base_url}/ws/bin");
    let mut out = Vec::with_capacity(64);
    loop {
        let Some(mut conn) = connect_with_backoff(&url, &account.name, &shutdown, &mut rng).await
        else {
            break;
        };
        account.set_connected(true);
        strategy.on_connect(Instant::now());
        out.clear();
        let end: Result<(), ConnError> = async {
            loop {
                let wake = strategy.next_wake();
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return Ok(()),
                    msg = conn.recv_bin() => match msg? {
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
                    },
                    () = tokio::time::sleep_until(wake) => strategy.on_timer(Instant::now(), &mut out),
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
                // Do not hammer a gateway that accepts and drops at once.
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_millis(rng.range(100, 300) as u64)) => {}
                }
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
