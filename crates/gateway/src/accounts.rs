//! Trading accounts: what risk limits, positions and self-trade prevention are
//! keyed by.
//!
//! `POST /accounts` issues a named account with an unguessable key. WebSocket
//! and REST sessions bind to it with that key, so its state survives
//! reconnects and spans several sessions. A session that does not bind gets an
//! ephemeral account of its own that ends with it.
//!
//! Both kinds count against a per-IP cap: a named account from its creation
//! until it expires (no bound session for `idle`), an ephemeral one while its
//! session lives. Self-service creation cannot stop one person from opening up
//! to the cap (from several addresses, more); a real venue gates account
//! creation behind identity checks.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::sessions::{new_token, CreateError};

#[derive(Debug)]
struct Named {
    id: u64,
    ip: IpAddr,
    /// Sessions bound right now.
    bound: usize,
    /// When the last bound session ended (or creation).
    last_used: Instant,
}

#[derive(Debug, Default)]
struct Inner {
    named: HashMap<String, Named>,
    /// Accounts (named and live ephemeral) per creating address.
    per_ip: HashMap<IpAddr, usize>,
}

impl Inner {
    fn release_ip(&mut self, ip: IpAddr) {
        if let Some(n) = self.per_ip.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                self.per_ip.remove(&ip);
            }
        }
    }

    fn take_ip(&mut self, ip: IpAddr, cap: usize) -> bool {
        let n = self.per_ip.entry(ip).or_insert(0);
        if *n >= cap {
            if *n == 0 {
                self.per_ip.remove(&ip);
            }
            return false;
        }
        *n += 1;
        true
    }
}

/// The account registry.
#[derive(Debug)]
pub(crate) struct Accounts {
    inner: Mutex<Inner>,
    idle: Duration,
    per_ip: usize,
}

#[derive(Debug)]
enum LeaseKind {
    Named(String),
    Ephemeral(IpAddr),
}

/// A session's hold on its account. Dropping it unbinds (named) or frees the
/// address's slot (ephemeral).
#[derive(Debug)]
pub(crate) struct AccountLease {
    accounts: Arc<Accounts>,
    pub id: u64,
    kind: LeaseKind,
}

impl AccountLease {
    /// The account ends with this session.
    pub(crate) fn is_ephemeral(&self) -> bool {
        matches!(self.kind, LeaseKind::Ephemeral(_))
    }
}

impl Drop for AccountLease {
    fn drop(&mut self) {
        let mut inner = self.accounts.lock();
        match &self.kind {
            LeaseKind::Named(key) => {
                if let Some(a) = inner.named.get_mut(key) {
                    a.bound -= 1;
                    a.last_used = Instant::now();
                }
            }
            LeaseKind::Ephemeral(ip) => inner.release_ip(*ip),
        }
    }
}

impl Accounts {
    pub(crate) fn new(idle: Duration, per_ip: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            idle,
            per_ip,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn idle(&self) -> Duration {
        self.idle
    }

    /// A new named account `id` created from `ip`; returns its key.
    pub(crate) fn create(&self, id: u64, ip: IpAddr) -> Result<String, CreateError> {
        let key = new_token().ok_or(CreateError::NoRandomness)?;
        let mut inner = self.lock();
        if !inner.take_ip(ip, self.per_ip) {
            return Err(CreateError::Full);
        }
        inner.named.insert(
            key.clone(),
            Named {
                id,
                ip,
                bound: 0,
                last_used: Instant::now(),
            },
        );
        Ok(key)
    }

    /// Binds a session to the named account with `key`.
    pub(crate) fn bind(self: &Arc<Self>, key: &str) -> Option<AccountLease> {
        let mut inner = self.lock();
        let a = inner.named.get_mut(key)?;
        a.bound += 1;
        a.last_used = Instant::now();
        let id = a.id;
        drop(inner);
        Some(AccountLease {
            accounts: self.clone(),
            id,
            kind: LeaseKind::Named(key.to_owned()),
        })
    }

    /// An ephemeral account `id` for a session from `ip` that did not bind.
    pub(crate) fn ephemeral(self: &Arc<Self>, id: u64, ip: IpAddr) -> Option<AccountLease> {
        if !self.lock().take_ip(ip, self.per_ip) {
            return None;
        }
        Some(AccountLease {
            accounts: self.clone(),
            id,
            kind: LeaseKind::Ephemeral(ip),
        })
    }

    /// Removes named accounts with no bound session for `idle`; returns their ids.
    pub(crate) fn expire(&self) -> Vec<u64> {
        let mut inner = self.lock();
        let idle = self.idle;
        let mut gone = Vec::new();
        inner.named.retain(|_, a| {
            let live = a.bound > 0 || a.last_used.elapsed() <= idle;
            if !live {
                gone.push((a.id, a.ip));
            }
            live
        });
        gone.into_iter()
            .map(|(id, ip)| {
                inner.release_ip(ip);
                id
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn caps_bind_and_expiry() {
        let a = Arc::new(Accounts::new(Duration::from_millis(30), 2));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let key = a.create(1, ip).unwrap();
        assert_eq!(key.len(), 64);
        let eph = a.ephemeral(2, ip).unwrap();
        assert!(eph.is_ephemeral());
        // Cap of 2 per address: named + ephemeral.
        assert_eq!(a.create(3, ip), Err(CreateError::Full));
        assert!(a.ephemeral(4, ip).is_none());
        assert!(a.ephemeral(5, other).is_some());
        drop(eph);
        let eph = a.ephemeral(6, ip).unwrap();
        drop(eph);

        let lease = a.bind(&key).unwrap();
        assert_eq!(lease.id, 1);
        assert!(!lease.is_ephemeral());
        assert!(a.bind("nope").is_none());
        std::thread::sleep(Duration::from_millis(50));
        assert!(a.expire().is_empty(), "bound accounts never expire");
        drop(lease);
        assert!(a.expire().is_empty(), "idle time restarts at unbind");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(a.expire(), vec![1]);
        assert!(a.bind(&key).is_none());
        // Its address slot is free again.
        assert!(a.create(7, ip).is_ok());
    }
}
