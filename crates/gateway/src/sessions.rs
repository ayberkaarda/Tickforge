//! REST sessions: bearer tokens that identify the owner of REST orders.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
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
    fn ended(&self) -> Ended {
        Ended {
            owner: self.owner,
            account: self.account.id,
            ephemeral: self.account.is_ephemeral(),
        }
    }
}

/// Token -> owner, with idle expiry.
///
/// An ended session (deleted or expired) stays in the map, refused by
/// [`RestSessions::touch`] and still counted against the caps, until the
/// bridge has been told to cancel its owner's orders
/// ([`RestSessions::next_closing`], [`RestSessions::closed`]). So close notices
/// are never lost, and the ones not yet delivered never number more than the
/// session cap.
#[derive(Debug)]
pub(crate) struct RestSessions {
    map: Mutex<HashMap<String, RestSession>>,
    /// Tokens of ended sessions whose close is not delivered yet, in order.
    closing: Mutex<VecDeque<String>>,
    /// Signals a new entry in `closing`.
    wake: Notify,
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
            closing: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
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
        if s.ended.is_cancelled() || s.last_used.elapsed() > self.idle {
            return None;
        }
        s.last_used = Instant::now();
        Some((s.owner, s.account.id, s.ended.clone()))
    }

    /// Ends a live session: refused from now on, its close queued. False
    /// for an unknown or already ended token.
    pub(crate) fn end(&self, token: &str) -> bool {
        let map = self.lock();
        let Some(s) = map.get(token).filter(|s| !s.ended.is_cancelled()) else {
            return false;
        };
        s.ended.cancel();
        drop(map);
        self.queue_close(token.to_owned());
        true
    }

    /// Ends the sessions idle for too long. Returns how many.
    pub(crate) fn expire(&self) -> usize {
        let gone: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, s)| !s.ended.is_cancelled() && s.last_used.elapsed() > self.idle)
            .map(|(token, s)| {
                s.ended.cancel();
                token.clone()
            })
            .collect();
        let n = gone.len();
        for token in gone {
            self.queue_close(token);
        }
        n
    }

    fn queue_close(&self, token: String) {
        self.closing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(token);
        self.wake.notify_one();
    }

    /// The oldest ended session whose close is not delivered yet.
    pub(crate) fn next_closing(&self) -> Option<(String, Ended)> {
        let token = self
            .closing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()?;
        let ended = self.lock().get(&token)?.ended();
        Some((token, ended))
    }

    /// The close of an ended session was delivered: forget it.
    pub(crate) fn closed(&self, token: &str) {
        self.lock().remove(token);
    }

    /// Waits until a session may have ended since the last
    /// [`Self::next_closing`] returned `None`.
    pub(crate) async fn closing(&self) {
        self.wake.notified().await;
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
        assert_eq!(s.expire(), 3);
        assert!(ended.is_cancelled(), "expiry ends the session");
        assert!(!s.end(&b), "already ended");
        assert!(!s.has_room(ip), "ended, close not delivered yet");
        let mut gone = Vec::new();
        while let Some((token, ended)) = s.next_closing() {
            gone.push(ended.owner);
            s.closed(&token);
        }
        gone.sort_unstable();
        assert_eq!(gone, vec![1, 2, 4]);
        assert!(s.has_room(ip));
    }
}
