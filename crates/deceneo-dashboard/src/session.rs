//! Who has signed in.
//!
//! A session is a random number that only the browser has, in a cookie. Here
//! there is its SHA-256 alone: what could be read in this memory opens nothing.
//! Nothing is on disk, so a restart signs everybody out, and that is how a new
//! password does it.

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

/// From the sign-in, however much it is used.
pub(crate) const LONGEST: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Without a request. An open page makes one every few seconds.
const IDLE: Duration = Duration::from_secs(24 * 60 * 60);
/// More devices than a house has. Only who knows the password can fill this up,
/// and then the one unused for longest goes.
const MAX: usize = 32;

#[derive(Debug, Default)]
pub(crate) struct Sessions(Vec<Session>);

#[derive(Debug)]
struct Session {
    hash: [u8; 32],
    since: Instant,
    used: Instant,
}

impl Sessions {
    /// Opens one. What it returns goes to the browser and is not kept.
    pub(crate) fn open(&mut self, now: Instant) -> Result<String, getrandom::Error> {
        let mut random = [0; 32];
        getrandom::fill(&mut random)?;
        let token = URL_SAFE_NO_PAD.encode(random);
        self.0.retain(|session| session.is_good(now));
        if self.0.len() >= MAX {
            let unused = self.0.iter().enumerate();
            let unused = unused.min_by_key(|(_, session)| session.used);
            if let Some((index, _)) = unused {
                self.0.remove(index);
            }
        }
        self.0.push(Session {
            hash: hash(&token),
            since: now,
            used: now,
        });
        Ok(token)
    }

    /// Whether this is an open session, which counts as using it.
    pub(crate) fn is_open(&mut self, token: &str, now: Instant) -> bool {
        self.0.retain(|session| session.is_good(now));
        // How long a comparison takes tells something of the hash, and nothing of
        // a number that has it.
        let hash = hash(token);
        let session = self.0.iter_mut().find(|session| session.hash == hash);
        session.is_some_and(|session| {
            session.used = now;
            true
        })
    }

    pub(crate) fn close(&mut self, token: &str) {
        let hash = hash(token);
        self.0.retain(|session| session.hash != hash);
    }
}

impl Session {
    fn is_good(&self, now: Instant) -> bool {
        now.duration_since(self.since) < LONGEST && now.duration_since(self.used) < IDLE
    }
}

fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token).into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn it_lasts_a_week_at_most() {
        let mut sessions = Sessions::default();
        let start = Instant::now();
        let token = sessions.open(start).unwrap();
        for hour in 0..7 * 24 {
            assert!(sessions.is_open(&token, start + hour * HOUR), "{hour}");
        }
        assert!(sessions.is_open(&token, start + LONGEST - SECOND));
        assert!(!sessions.is_open(&token, start + LONGEST));
        assert!(sessions.0.is_empty());
    }

    #[test]
    fn it_ends_after_a_day_without_use() {
        let mut sessions = Sessions::default();
        let start = Instant::now();
        let token = sessions.open(start).unwrap();
        let used = start + IDLE - SECOND;
        assert!(sessions.is_open(&token, used));
        assert!(sessions.is_open(&token, used + IDLE - SECOND));
        assert!(!sessions.is_open(&token, used + 2 * IDLE));
    }

    #[test]
    fn closing_one_leaves_the_others() {
        let mut sessions = Sessions::default();
        let now = Instant::now();
        let (one, other) = (sessions.open(now).unwrap(), sessions.open(now).unwrap());
        sessions.close(&one);
        sessions.close("never opened");
        assert!(!sessions.is_open(&one, now));
        assert!(sessions.is_open(&other, now));
    }

    #[test]
    fn they_are_random_and_only_a_hash_is_kept() {
        let mut sessions = Sessions::default();
        let now = Instant::now();
        let tokens: HashSet<String> = (0..MAX).map(|_| sessions.open(now).unwrap()).collect();
        assert_eq!(tokens.len(), MAX);
        for token in &tokens {
            // 256 bits.
            assert_eq!(URL_SAFE_NO_PAD.decode(token).unwrap().len(), 32);
            assert!(!format!("{sessions:?}").contains(token.as_str()));
        }
        for wrong in ["", "x", &"A".repeat(43)] {
            assert!(!sessions.is_open(wrong, now), "{wrong}");
        }
    }

    #[test]
    fn there_are_only_so_many() {
        let mut sessions = Sessions::default();
        let start = Instant::now();
        let first = sessions.open(start).unwrap();
        let second = sessions.open(start).unwrap();
        for _ in 2..MAX {
            sessions.open(start).unwrap();
        }
        assert!(sessions.is_open(&first, start + SECOND));
        sessions.open(start + 2 * SECOND).unwrap();
        assert_eq!(sessions.0.len(), MAX);
        // The one that was used is still there, and another has gone.
        assert!(sessions.is_open(&first, start + 2 * SECOND));
        assert!(!sessions.is_open(&second, start + 2 * SECOND));
    }
}
