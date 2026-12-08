//! REST sessions: bearer tokens that identify the owner of REST orders.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct RestSession {
    owner: u64,
    last_used: Instant,
}

/// Token -> owner, with idle expiry.
#[derive(Debug)]
pub(crate) struct RestSessions {
    map: Mutex<HashMap<String, RestSession>>,
    idle: Duration,
    max: usize,
}

/// Why a session could not be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreateError {
    Full,
    NoRandomness,
}

/// 256 bits from the OS random source, hex-encoded.
fn new_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let mut s = String::with_capacity(64);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    Some(s)
}

impl RestSessions {
    pub(crate) fn new(idle: Duration, max: usize) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            idle,
            max,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, RestSession>> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn idle(&self) -> Duration {
        self.idle
    }

    /// A new session for `owner`.
    pub(crate) fn create(&self, owner: u64) -> Result<String, CreateError> {
        let token = new_token().ok_or(CreateError::NoRandomness)?;
        let mut map = self.lock();
        if map.len() >= self.max {
            return Err(CreateError::Full);
        }
        map.insert(
            token.clone(),
            RestSession {
                owner,
                last_used: Instant::now(),
            },
        );
        Ok(token)
    }

    /// The owner of a live token, refreshing its idle timer.
    pub(crate) fn touch(&self, token: &str) -> Option<u64> {
        let mut map = self.lock();
        let s = map.get_mut(token)?;
        if s.last_used.elapsed() > self.idle {
            return None;
        }
        s.last_used = Instant::now();
        Some(s.owner)
    }

    /// Ends a session; returns its owner.
    pub(crate) fn remove(&self, token: &str) -> Option<u64> {
        self.lock().remove(token).map(|s| s.owner)
    }

    /// Removes expired sessions; returns their owners.
    pub(crate) fn expire(&self) -> Vec<u64> {
        let mut gone = Vec::new();
        self.lock().retain(|_, s| {
            let live = s.last_used.elapsed() <= self.idle;
            if !live {
                gone.push(s.owner);
            }
            live
        });
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_expire() {
        let s = RestSessions::new(Duration::from_millis(20), 2);
        let a = s.create(1).unwrap();
        let b = s.create(2).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        assert_eq!(s.create(3), Err(CreateError::Full));
        assert_eq!(s.touch(&a), Some(1));
        assert_eq!(s.touch("nope"), None);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(s.touch(&a), None);
        let mut gone = s.expire();
        gone.sort_unstable();
        assert_eq!(gone, vec![1, 2]);
        assert_eq!(s.remove(&b), None);
    }
}
