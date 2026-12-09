//! Per-bot inventory, cash and counters, updated from execution reports.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use engine::Side;

/// What a bot has done so far. Cash and inventory follow fills only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountState {
    /// Net position in lots (long positive).
    pub inventory: i64,
    /// Cash in ticks x lots: sells add, buys subtract.
    pub cash: i64,
    /// Fill reports received (partial or full).
    pub fills: u64,
    /// Lots traded.
    pub volume: u64,
    /// Messages sent to the gateway (new, cancel, amend).
    pub sent: u64,
    /// Messages received from the gateway (reports and errors).
    pub received: u64,
    /// Rejected requests and error replies.
    pub rejects: u64,
    /// Rejects per wire reason (`price_band`, `position_limit`, ...), plus
    /// `self_trade` for orders cancelled by self-trade prevention.
    pub rejects_by_reason: BTreeMap<String, u64>,
    /// Connections lost while the bot wanted to stay connected.
    pub disconnects: u64,
    /// Currently connected to the gateway.
    pub connected: bool,
}

impl AccountState {
    /// Books a fill of `qty` lots at `price` on `side`.
    pub fn on_fill(&mut self, side: Side, price: i64, qty: i64) {
        let signed = match side {
            Side::Buy => qty,
            Side::Sell => -qty,
        };
        self.inventory += signed;
        self.cash -= signed * price;
        self.fills += 1;
        self.volume += qty.unsigned_abs();
    }

    /// Mark-to-market PnL in ticks x lots at `mark`.
    #[must_use]
    pub fn pnl(&self, mark: f64) -> f64 {
        self.cash as f64 + self.inventory as f64 * mark
    }
}

/// Kind of bot, for logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotKind {
    Maker,
    Taker,
    Whale,
    MarketData,
}

impl BotKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Maker => "maker",
            Self::Taker => "taker",
            Self::Whale => "whale",
            Self::MarketData => "md",
        }
    }
}

/// A bot's account, shared between the bot task and observers.
#[derive(Debug)]
pub struct Account {
    pub name: String,
    pub kind: BotKind,
    state: Mutex<AccountState>,
}

impl Account {
    #[must_use]
    pub fn new(name: String, kind: BotKind) -> Arc<Self> {
        Arc::new(Self {
            name,
            kind,
            state: Mutex::new(AccountState::default()),
        })
    }

    /// Locks the state (a poisoned lock is still usable: the state is plain data).
    pub fn lock(&self) -> MutexGuard<'_, AccountState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[must_use]
    pub fn snapshot(&self) -> AccountState {
        self.lock().clone()
    }

    pub fn set_connected(&self, connected: bool) {
        self.lock().connected = connected;
    }

    pub fn record_disconnect(&self) {
        let mut s = self.lock();
        s.connected = false;
        s.disconnects += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_move_inventory_cash_and_pnl() {
        let mut a = AccountState::default();
        a.on_fill(Side::Buy, 100, 10);
        a.on_fill(Side::Sell, 103, 4);
        assert_eq!(a.inventory, 6);
        assert_eq!(a.cash, -1000 + 412);
        assert_eq!(a.fills, 2);
        assert_eq!(a.volume, 14);
        // Marked at 101: 6 * 101 - 588 = 18.
        assert!((a.pnl(101.0) - 18.0).abs() < 1e-9);
        a.on_fill(Side::Sell, 102, 6);
        assert_eq!(a.inventory, 0);
        assert!((a.pnl(5.0) - 24.0).abs() < 1e-9, "flat PnL is realised");
    }
}
