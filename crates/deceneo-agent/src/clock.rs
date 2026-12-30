//! The two clocks of the agent.
//!
//! The wall clock says what time it is, and it can jump: a node that has just
//! booted corrects it some ten seconds later, by any amount. It is used only
//! for what is written in wall time by someone else: the validity of a signed
//! command and the `until` of a `keep_awake`.
//!
//! The monotonic clock only moves forward, at the speed of real time. It says
//! how long something has lasted, so everything that decides about a power-off
//! is measured on it. Its zero means nothing, so its readings cannot be
//! compared with the ones of the wall clock although both are [`UnixMs`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use deceneo_proto::{Clock, SystemClock, UnixMs};

/// Milliseconds since the clock was made.
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> UnixMs {
        UnixMs(millis(self.origin.elapsed()))
    }
}

/// The clocks the agent runs on; tests drive one or both by hand.
#[derive(Clone)]
pub struct Clocks {
    pub wall: Arc<dyn Clock>,
    pub monotonic: Arc<dyn Clock>,
}

impl Clocks {
    pub fn system() -> Self {
        Self {
            wall: Arc::new(SystemClock),
            monotonic: Arc::new(MonotonicClock::new()),
        }
    }
}

pub(crate) fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The time from `earlier` to `later`; zero if they are the other way round.
pub(crate) fn between(earlier: UnixMs, later: UnixMs) -> Duration {
    let ms = later.0.saturating_sub(earlier.0);
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// `at` plus `duration`.
pub(crate) fn after(at: UnixMs, duration: Duration) -> UnixMs {
    UnixMs(at.0.saturating_add(millis(duration)))
}
