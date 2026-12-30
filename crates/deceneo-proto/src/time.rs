//! Wall-clock time as an injectable dependency.
//!
//! Anything that makes a decision based on the time takes a [`Clock`], so tests
//! can drive time by hand and never have to sleep.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Milliseconds since the Unix epoch. A bare number in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct UnixMs(pub i64);

pub trait Clock: Send + Sync {
    fn now(&self) -> UnixMs;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> UnixMs {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(since) => UnixMs(millis(since)),
            // The system clock is set before 1970.
            Err(before) => UnixMs(-millis(before.duration())),
        }
    }
}

/// A clock that moves only when told to. Share it as `Arc<dyn Clock>` and keep
/// an `Arc<ManualClock>` to drive it.
#[derive(Debug)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn new(start: UnixMs) -> Self {
        Self(AtomicI64::new(start.0))
    }

    pub fn advance(&self, by: Duration) {
        let by = millis(by);
        let mut current = self.0.load(Ordering::SeqCst);
        // Retry until no other thread has changed the value in between.
        while let Err(actual) = self.0.compare_exchange_weak(
            current,
            current.saturating_add(by),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            current = actual;
        }
    }

    pub fn set(&self, to: UnixMs) {
        self.0.store(to.0, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> UnixMs {
        UnixMs(self.0.load(Ordering::SeqCst))
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
