//! Decides when the node has been idle for long enough to be powered off: a
//! pure function of what it was told and of the time it is given.
//!
//! `now` is always a reading of the **monotonic** clock (see [`crate::clock`]):
//! a correction of the wall clock must neither look like hours of inactivity
//! nor postpone the power-off.
//!
//! # Rules
//!
//! - The node may be powered off when three things hold together: no request
//!   for the idle timeout, no operation running, no `keep_awake` in force.
//! - **Unknown is not zero.** While llama-swap does not answer nobody can say
//!   that no request is running, so the idle timeout does not count: the
//!   longer orphan timeout does, from the moment the answers stopped. When
//!   llama-swap answers again the idle period starts from zero.
//! - **A node that nobody uses goes off in the end.** A llama-swap that keeps
//!   coming and going would restart both periods for ever, and so would a
//!   fault that makes every power-off be given up. If no request has been seen
//!   for the two timeouts together, that is enough: [`Trigger::Unseen`]. That
//!   time counts from the end of the last request, `keep_awake` or command,
//!   and nothing else starts it again: not a power-off given up for another
//!   reason, nor a command that asks for the power-off. The next attempt comes
//!   after the shorter of the two timeouts, not at once.
//! - A node whose network card would not wake it is never powered off: nobody
//!   could switch it on again. A setting that could not be read does not
//!   block.

use std::time::Duration;

use deceneo_proto::{InferenceState, UnixMs};

use crate::clock::between;
use crate::shutdown::Trigger;

/// What can be said about the node now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Something is running, or somebody asked to keep the node on.
    Busy,
    /// Nothing is going on, for this long; not long enough, or the node could
    /// not be switched on again.
    IdleFor(Duration),
    PowerOff {
        trigger: Trigger,
        reason: String,
    },
}

/// The requests llama-swap is serving, as far as anybody can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Requests {
    Known(u32),
    Unknown,
}

#[derive(Debug)]
pub struct IdleTracker {
    idle: Duration,
    orphan: Duration,
    requests: Requests,
    /// When the present stretch began: of answers with nothing in flight, or
    /// of silence.
    since: UnixMs,
    /// When somebody was last seen to need the node: a request, a command. The
    /// end of a `keep_awake` counts too, see [`Self::last_needed`].
    needed_at: UnixMs,
    /// When a power-off was last given up for another reason, since then.
    given_up: Option<UnixMs>,
    /// The last `keep_awake`: when it ends, and its reason.
    keep_awake: Option<(UnixMs, String)>,
    operation: bool,
    wake_on_lan: Option<bool>,
}

impl IdleTracker {
    /// Nothing is known about llama-swap yet: the orphan timeout counts from
    /// `now`.
    pub fn new(idle: Duration, orphan: Duration, now: UnixMs) -> Self {
        Self {
            idle,
            orphan,
            requests: Requests::Unknown,
            since: now,
            needed_at: now,
            given_up: None,
            keep_awake: None,
            operation: false,
            wake_on_lan: None,
        }
    }

    pub fn set_timeouts(&mut self, idle: Duration, orphan: Duration) {
        self.idle = idle;
        self.orphan = orphan;
    }

    /// What llama-swap is doing; `None` when it does not answer.
    pub fn inference(&mut self, state: Option<&InferenceState>, now: UnixMs) {
        let requests = match state {
            Some(state) => Requests::Known(state.in_flight),
            None => Requests::Unknown,
        };
        let running = |requests| matches!(requests, Requests::Known(1..));
        if running(self.requests) || running(requests) {
            self.needed(now);
        }
        if requests != self.requests {
            self.requests = requests;
            self.since = now;
        }
    }

    /// Keeps the node on until `until`, which may be sooner than what was asked
    /// before: the last one counts.
    pub fn keep_awake(&mut self, reason: String, until: UnixMs) {
        self.keep_awake = Some((until, reason));
    }

    /// The `keep_awake` in force ends now, as it would have by itself later.
    /// False if there is none.
    pub fn end_keep_awake(&mut self, now: UnixMs) -> bool {
        match &mut self.keep_awake {
            Some((end, _)) if *end > now => {
                *end = now;
                true
            }
            _ => false,
        }
    }

    /// Why the node is being kept on, if it is.
    pub fn kept_awake_by(&self, now: UnixMs) -> Option<&str> {
        self.keep_awake
            .as_ref()
            .filter(|(end, _)| *end > now)
            .map(|(_, reason)| reason.as_str())
    }

    /// While one runs the node is not idle. Whether its end starts the long
    /// period again is for the caller to say: see [`Self::needed`].
    pub fn operation(&mut self, running: bool) {
        self.operation = running;
    }

    /// Somebody has needed the node until now: the long period starts again.
    pub fn needed(&mut self, now: UnixMs) {
        self.needed_at = now;
        self.given_up = None;
    }

    pub fn wake_on_lan(&mut self, enabled: Option<bool>) {
        self.wake_on_lan = enabled;
    }

    /// Counts from zero again: a power-off was given up.
    pub fn restart(&mut self, now: UnixMs) {
        self.since = now;
        if self.is_needed(now) {
            self.needed(now);
        } else {
            self.given_up = Some(now);
        }
    }

    fn is_needed(&self, now: UnixMs) -> bool {
        matches!(self.requests, Requests::Known(1..))
            || self.operation
            || self.kept_awake_by(now).is_some()
    }

    /// When the long period began. A `keep_awake` that is over counts until
    /// its end, although nothing happens in that moment.
    fn last_needed(&self, now: UnixMs) -> UnixMs {
        let kept = self.keep_awake.as_ref().map(|(end, _)| *end);
        let kept = kept.filter(|end| *end <= now);
        kept.map_or(self.needed_at, |end| end.max(self.needed_at))
    }

    pub fn verdict(&self, now: UnixMs) -> Verdict {
        if self.is_needed(now) {
            return Verdict::Busy;
        }
        let quiet = between(self.since, now);
        let last_needed = self.last_needed(now);
        let unseen = between(last_needed, now);
        let given_up = self.given_up.filter(|given_up| *given_up >= last_needed);
        // The shorter one: the usual attempts may come that often, and each is
        // given up.
        let pause = self.idle.min(self.orphan);
        let is_unseen = unseen >= self.idle.saturating_add(self.orphan)
            && given_up.is_none_or(|given_up| between(given_up, now) >= pause);
        let trigger = match self.requests {
            // The usual way has been tried, and did not work.
            _ if is_unseen && given_up.is_some() => Trigger::Unseen,
            Requests::Unknown if quiet >= self.orphan => Trigger::Orphan,
            Requests::Known(_) if quiet >= self.idle => Trigger::Idle,
            _ if is_unseen => Trigger::Unseen,
            _ => return Verdict::IdleFor(quiet),
        };
        if self.wake_on_lan == Some(false) {
            return Verdict::IdleFor(quiet);
        }
        let reason = match trigger {
            Trigger::Orphan => format!("llama-swap has not answered for {} s", quiet.as_secs()),
            Trigger::Unseen => format!("no requests seen for {} s", unseen.as_secs()),
            _ => format!("no requests for {} s", quiet.as_secs()),
        };
        Verdict::PowerOff { trigger, reason }
    }
}
