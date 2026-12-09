//! REST sessions: bearer tokens that identify the owner of REST orders.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::accounts::AccountLease;

#[derive(Debug)]
struct RestSession {
    owner: u64,
    last_used: Instant,
    ip: IpAddr,
    account: AccountLease,
    /// Cancelled when the session ends (see `Owner::ended`).
    ended: CancellationToken,
}

/// A REST session that ended (expired or deleted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ended {
    pub owner: u64,
    pub account: u64,
    /// The account ended with the session.
    pub ephemeral: bool,
}

impl RestSession {
    /// Marks the session ended, before its owner's orders are cancelled.
    fn end(&self) -> Ended {
        self.ended.cancel();
        Ended {
            owner: self.owner,
            account: self.account.id,
            ephemeral: self.account.is_ephemeral(),
        }
    }
}

/// Token -> owner, with idle expiry.
#[derive(Debug)]
pub(crate) struct RestSessions {
    map: Mutex<HashMap<String, RestSession>>,
    idle: Duration,
    max: usize,
    max_per_ip: usize,
}

/// Why a session could not be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreateError {
    Full,
    NoRandomness,
}

/// 256 bits from the OS random source, hex-encoded.
pub(crate) fn new_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let mut s = String::with_capacity(64);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    Some(s)
}

impl RestSessions {
    pub(crate) fn new(idle: Duration, max: usize, max_per_ip: usize) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            idle,
            max,
            max_per_ip,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, RestSession>> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn idle(&self) -> Duration {
        self.idle
    }

    /// Whether `ip` may open another session (checked before an ephemeral
    /// account is taken for it).
    pub(crate) fn has_room(&self, ip: IpAddr) -> bool {
        let map = self.lock();
        map.len() < self.max && map.values().filter(|s| s.ip == ip).count() < self.max_per_ip
    }

    /// A new session for `owner` from `ip`, trading on `account`.
    pub(crate) fn create(
        &self,
        owner: u64,
        ip: IpAddr,
        account: AccountLease,
    ) -> Result<String, CreateError> {
        let token = new_token().ok_or(CreateError::NoRandomness)?;
        let mut map = self.lock();
        if map.len() >= self.max || map.values().filter(|s| s.ip == ip).count() >= self.max_per_ip {
            return Err(CreateError::Full);
        }
        map.insert(
            token.clone(),
            RestSession {
                owner,
                last_used: Instant::now(),
                ip,
                account,
                ended: CancellationToken::new(),
            },
        );
        Ok(token)
    }

    /// The owner, account and end signal of a live token, refreshing its
    /// idle timer.
    pub(crate) fn touch(&self, token: &str) -> Option<(u64, u64, CancellationToken)> {
        let mut map = self.lock();
        let s = map.get_mut(token)?;
        if s.last_used.elapsed() > self.idle {
            return None;
        }
        s.last_used = Instant::now();
        Some((s.owner, s.account.id, s.ended.clone()))
    }

    /// Ends a session.
    pub(crate) fn remove(&self, token: &str) -> Option<Ended> {
        self.lock().remove(token).map(|s| s.end())
    }

    /// Removes expired sessions.
    pub(crate) fn expire(&self) -> Vec<Ended> {
        let mut gone = Vec::new();
        self.lock().retain(|_, s| {
            let live = s.last_used.elapsed() <= self.idle;
            if !live {
                gone.push(s.end());
            }
            live
        });
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Accounts;
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    #[test]
    fn tokens_are_random_capped_per_ip_and_expire() {
        let accounts = Arc::new(Accounts::new(Duration::from_secs(60), 100));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let lease = |id| accounts.ephemeral(id, ip).unwrap();
        let s = RestSessions::new(Duration::from_millis(20), 3, 2);
        let a = s.create(1, ip, lease(11)).unwrap();
        let b = s.create(2, ip, lease(12)).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        assert!(!s.has_room(ip));
        assert_eq!(s.create(3, ip, lease(13)), Err(CreateError::Full));
        assert!(s.has_room(other));
        s.create(4, other, lease(14)).unwrap();
        assert_eq!(
            s.create(5, other, lease(15)),
            Err(CreateError::Full),
            "global cap"
        );
        let (owner, account, ended) = s.touch(&a).unwrap();
        assert_eq!((owner, account), (1, 11));
        assert_eq!(s.touch("nope"), None);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(s.touch(&a), None);
        let mut gone: Vec<u64> = s.expire().iter().map(|e| e.owner).collect();
        gone.sort_unstable();
        assert_eq!(gone, vec![1, 2, 4]);
        assert!(ended.is_cancelled(), "expiry ends the session");
        assert!(s.remove(&b).is_none());
    }
}
