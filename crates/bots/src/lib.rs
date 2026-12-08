//! Tickforge trading bots: market makers, takers and an occasional whale that
//! keep the demo market alive through the gateway.
//!
//! ```text
//! fair-value walk --watch--> makers --/ws/bin--> gateway
//! /ws (conflated) --> md feed --watch--> takers, whale --/ws/bin--> gateway
//! ```
//!
//! Every bot owns one binary order-entry socket (its own owner at the gateway,
//! so cancel-on-disconnect cleans up after it). One JSON socket follows the
//! book for the bots that need to see it. All randomness derives from one seed.

pub mod account;
pub mod bot;
pub mod config;
pub mod conn;
pub mod maker;
pub mod md;
pub mod quoting;
pub mod rng;
pub mod taker;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use crate::account::{Account, AccountState, BotKind};
pub use crate::config::Config;
use crate::maker::Maker;
use crate::md::Top;
use crate::quoting::FairWalk;
use crate::rng::Rng;
use crate::taker::{Taker, Whale};

/// Mean reversion per fair-value step (keeps the walk near the start price).
const FAIR_REVERSION: f64 = 0.005;

/// Stream ids for [`Rng::derive`]: fixed per role so adding takers does not
/// change the makers' parameters.
const STREAM_FAIR: u64 = 0;
const STREAM_MD: u64 = 1;
const STREAM_WHALE: u64 = 2;
const STREAM_MAKER: u64 = 1_000;
const STREAM_TAKER: u64 = 2_000;

/// A running set of bots.
#[derive(Debug)]
pub struct Swarm {
    accounts: Vec<Arc<Account>>,
    fair: watch::Receiver<f64>,
    top: watch::Receiver<Top>,
    trades: Arc<AtomicU64>,
    tasks: JoinSet<()>,
    shutdown: CancellationToken,
}

impl Swarm {
    /// Starts the fair-value walk, the market-data feed and every bot. Must be
    /// called inside a tokio runtime. The bots stop when `shutdown` fires.
    #[must_use]
    pub fn start(config: &Config, shutdown: CancellationToken) -> Self {
        let config = config.clone().clamped();
        let (per_maker, per_taker) = config.rates();
        tracing::info!(
            url = %config.gateway_url,
            makers = config.makers,
            takers = config.takers,
            whale = config.whale,
            target_ops = config.target_ops,
            seed = config.seed,
            "starting bots"
        );
        let mut tasks = JoinSet::new();
        let start = config.start_price as f64;
        let (fair_tx, fair) = watch::channel(start);
        let (top_tx, top) = watch::channel(Top::default());
        let trades = Arc::new(AtomicU64::new(0));
        let mut accounts = Vec::new();

        {
            let mut rng = Rng::derive(config.seed, STREAM_FAIR);
            let mut walk = FairWalk::new(start, config.fair_sigma, FAIR_REVERSION);
            let step = config.fair_step;
            let stop = shutdown.clone();
            tasks.spawn(async move {
                let mut ticker = tokio::time::interval(step);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        _ = ticker.tick() => { fair_tx.send_replace(walk.step(&mut rng)); }
                    }
                }
            });
        }

        let md_account = Account::new("md".into(), BotKind::MarketData);
        accounts.push(md_account.clone());
        tasks.spawn(md::run(
            config.gateway_url.clone(),
            config.md_conflate_ms,
            top_tx,
            trades.clone(),
            md_account,
            shutdown.clone(),
            Rng::derive(config.seed, STREAM_MD),
        ));

        for i in 0..config.makers {
            let account = Account::new(format!("maker-{i}"), BotKind::Maker);
            accounts.push(account.clone());
            let mut rng = Rng::derive(config.seed, STREAM_MAKER + i as u64);
            let conn_rng = Rng::new(rng.next_u64());
            let maker = Maker::new(config.levels, per_maker, fair.clone(), account.clone(), rng);
            tasks.spawn(bot::drive(
                maker,
                config.gateway_url.clone(),
                account,
                shutdown.clone(),
                conn_rng,
            ));
        }
        for i in 0..config.takers {
            let account = Account::new(format!("taker-{i}"), BotKind::Taker);
            accounts.push(account.clone());
            let mut rng = Rng::derive(config.seed, STREAM_TAKER + i as u64);
            let conn_rng = Rng::new(rng.next_u64());
            let taker = Taker::new(per_taker, top.clone(), fair.clone(), account.clone(), rng);
            tasks.spawn(bot::drive(
                taker,
                config.gateway_url.clone(),
                account,
                shutdown.clone(),
                conn_rng,
            ));
        }
        if config.whale {
            let account = Account::new("whale".into(), BotKind::Whale);
            accounts.push(account.clone());
            let mut rng = Rng::derive(config.seed, STREAM_WHALE);
            let conn_rng = Rng::new(rng.next_u64());
            let whale = Whale::new(config.whale_interval, top.clone(), account.clone(), rng);
            tasks.spawn(bot::drive(
                whale,
                config.gateway_url.clone(),
                account,
                shutdown.clone(),
                conn_rng,
            ));
        }

        {
            let accounts = accounts.clone();
            let fair = fair.clone();
            let trades = trades.clone();
            let stop = shutdown.clone();
            let every = config.log_interval;
            tasks.spawn(async move {
                let mut ticker = tokio::time::interval(every);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        _ = ticker.tick() => log_summary(&accounts, *fair.borrow(), trades.load(Ordering::Relaxed)),
                    }
                }
            });
        }

        Self {
            accounts,
            fair,
            top,
            trades,
            tasks,
            shutdown,
        }
    }

    /// Every bot's account (the market-data feed included).
    #[must_use]
    pub fn accounts(&self) -> &[Arc<Account>] {
        &self.accounts
    }

    /// Current fair value.
    #[must_use]
    pub fn fair(&self) -> f64 {
        *self.fair.borrow()
    }

    /// The market-data feed's view of the book.
    #[must_use]
    pub fn top(&self) -> Top {
        self.top.borrow().clone()
    }

    /// Trades seen on the market-data feed.
    #[must_use]
    pub fn trades_seen(&self) -> u64 {
        self.trades.load(Ordering::Relaxed)
    }

    /// Stops every bot (closing its socket, which cancels its orders) and
    /// returns the final accounts.
    pub async fn stop(mut self) -> Vec<(String, AccountState)> {
        self.shutdown.cancel();
        while let Some(res) = self.tasks.join_next().await {
            if let Err(e) = res {
                tracing::error!(error = %e, "bot task failed");
            }
        }
        log_summary(&self.accounts, self.fair(), self.trades_seen());
        self.accounts
            .iter()
            .map(|a| (a.name.clone(), a.snapshot()))
            .collect()
    }
}

/// Logs inventory and PnL per bot, marked at the fair value.
fn log_summary(accounts: &[Arc<Account>], fair: f64, trades: u64) {
    let mut sent = 0;
    for a in accounts {
        let s = a.snapshot();
        sent += s.sent;
        if a.kind == BotKind::MarketData {
            continue;
        }
        tracing::info!(
            bot = %a.name,
            kind = a.kind.as_str(),
            inventory = s.inventory,
            pnl = s.pnl(fair).round() as i64,
            fills = s.fills,
            volume = s.volume,
            sent = s.sent,
            rejects = s.rejects,
            disconnects = s.disconnects,
            connected = s.connected,
            "bot"
        );
    }
    tracing::info!(fair = fair.round() as i64, trades, sent, "swarm");
}
