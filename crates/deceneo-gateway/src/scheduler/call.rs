//! One call, from the queue to its end, as the scheduler keeps it.

use std::time::Duration;

use deceneo_proto::{ClientSpec, NodeId, TrafficClass, UnixMs};
use tokio::sync::watch;

use super::ticket::{WaitFailure, WaitState};
use crate::auth::{AuthError, owner};
use crate::routing::{Active, CallId, Waiting};
use crate::store::{CallRecord, Outcome};
use crate::usage::Usage;

/// Where the call is.
#[derive(Debug)]
enum Stage {
    /// In the queue since then.
    Waiting { since: UnixMs },
    /// Sent to the node.
    Running { node: NodeId },
    /// Preempted, to give its place to another call: still on the node until the
    /// proxy says that it has let go.
    Preempting { node: NodeId, place_for: CallId },
    /// Its node is gone, with nothing delivered: neither waiting nor running
    /// until the proxy says that it has let go.
    Lost,
}

#[derive(Debug)]
pub(super) struct Call {
    /// The row of the call, filled in as it goes.
    pub(super) record: CallRecord,
    key_sha256: String,
    /// Its key is not accepted any more. It ends when it waits: if it is
    /// running, it goes on to its end.
    pub(super) refused: Option<AuthError>,
    stage: Stage,
    /// How many times it has been sent to a node.
    attempt: u64,
    /// Time spent in the queue before the last time it entered it.
    waited: Duration,
    /// Part of the answer belongs to the client.
    delivered: bool,
    /// It has already gone back to the queue because its node was lost, or
    /// gave no answer.
    retried: bool,
    state: watch::Sender<WaitState>,
}

/// From `since` to `now`; zero if the clock was set back.
pub(super) fn elapsed(since: UnixMs, now: UnixMs) -> Duration {
    Duration::from_millis(u64::try_from(now.0.saturating_sub(since.0)).unwrap_or(0))
}

impl Call {
    /// A call that enters the queue now.
    pub(super) fn new(
        record: CallRecord,
        key_sha256: String,
        now: UnixMs,
    ) -> (Self, watch::Receiver<WaitState>) {
        let (state, events) = watch::channel(WaitState::Queued);
        let call = Self {
            record,
            key_sha256,
            refused: None,
            stage: Stage::Waiting { since: now },
            attempt: 0,
            waited: Duration::ZERO,
            delivered: false,
            retried: false,
            state,
        };
        (call, events)
    }

    /// Looks again at the key the call was made with.
    pub(super) fn check_key(&mut self, clients: &[ClientSpec]) {
        self.refused = owner(&self.key_sha256, clients).err();
    }

    pub(super) fn is_waiting(&self) -> bool {
        matches!(self.stage, Stage::Waiting { .. })
    }

    /// The node the call is running on, whether it is being interrupted or
    /// not.
    pub(super) fn node(&self) -> Option<&NodeId> {
        match &self.stage {
            Stage::Running { node } | Stage::Preempting { node, .. } => Some(node),
            Stage::Waiting { .. } | Stage::Lost => None,
        }
    }

    /// `attempt` is the one the call is on, and it is not over.
    pub(super) fn is_on(&self, attempt: u64) -> bool {
        self.attempt == attempt && !self.is_waiting()
    }

    /// The call has been taken back, and the proxy has not let go of it yet.
    fn is_taken_back(&self) -> bool {
        matches!(self.stage, Stage::Preempting { .. } | Stage::Lost)
    }

    /// If the clock was set back, the wait goes on from the new time.
    pub(super) fn follow_clock(&mut self, now: UnixMs) {
        if let Stage::Waiting { since } = &mut self.stage {
            *since = (*since).min(now);
        }
    }

    pub(super) fn as_waiting(&self, id: CallId, now: UnixMs) -> Option<Waiting> {
        let Stage::Waiting { since } = self.stage else {
            return None;
        };
        Some(Waiting {
            call: id,
            model: self.record.model.clone(),
            class: self.record.class,
            waited: self.waited.saturating_add(elapsed(since, now)),
            session_node: None,
        })
    }

    pub(super) fn as_active(&self, id: CallId, max_preemptions: u8) -> Option<Active> {
        let node = self.node()?.clone();
        let preempted_for = match self.stage {
            Stage::Preempting { place_for, .. } => Some(place_for),
            _ => None,
        };
        let preempting = preempted_for.is_some();
        Some(Active {
            call: id,
            node,
            model: self.record.model.clone(),
            class: self.record.class,
            preemptible: self.record.class == TrafficClass::Batch
                && !preempting
                && !self.delivered
                && self.record.preemptions < max_preemptions,
            preempting,
            preempted_for,
        })
    }

    /// Tells the proxy where the waiting call stands, if that has changed.
    pub(super) fn report(&mut self, state: WaitState) {
        // These are what a cold start is made of.
        self.record.cold_start |= matches!(
            state,
            WaitState::Waking | WaitState::AgentConnected | WaitState::Loading
        );
        self.state.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
    }

    pub(super) fn dispatch(&mut self, node: NodeId, base_url: String, loaded: bool, now: UnixMs) {
        if let Stage::Waiting { since } = self.stage {
            self.waited = self.waited.saturating_add(elapsed(since, now));
        }
        self.record.node = Some(node.clone());
        self.record.dispatched_at = Some(now);
        self.record.cold_start |= !loaded;
        self.stage = Stage::Running { node: node.clone() };
        self.attempt += 1;
        self.state.send_replace(WaitState::Go {
            attempt: self.attempt,
            node,
            base_url,
            loaded,
        });
    }

    /// Takes the call back from its node, for `place_for` to have its place,
    /// unless its answer has begun.
    pub(super) fn preempt(&mut self, place_for: CallId) {
        if let Stage::Running { node } = &self.stage
            && !self.delivered
        {
            self.stage = Stage::Preempting {
                node: node.clone(),
                place_for,
            };
            self.take_back();
        }
    }

    /// Nothing else may be published until the proxy has answered: it may not
    /// have looked since before `Go`.
    fn take_back(&self) {
        let attempt = self.attempt;
        self.state.send_replace(WaitState::TakenBack { attempt });
    }

    /// The proxy wants to pass the answer on: granted if the call is still
    /// its to serve.
    pub(super) fn deliver(&mut self, now: UnixMs) -> bool {
        if !matches!(self.stage, Stage::Running { .. }) {
            return false;
        }
        self.delivered = true;
        self.record.first_byte_at.get_or_insert(now);
        true
    }

    /// The node is gone with the call on it. `false`: the call cannot be
    /// tried again and must be ended.
    pub(super) fn lose_node(&mut self) -> bool {
        if self.is_taken_back() {
            // It was leaving anyway.
            return true;
        }
        if self.delivered || self.retried {
            return false;
        }
        self.stage = Stage::Lost;
        self.take_back();
        true
    }

    /// The proxy has let go of the node: back to the queue.
    /// `false`: the call cannot be tried again and must be ended.
    pub(super) fn release(&mut self, now: UnixMs) -> bool {
        match self.stage {
            Stage::Waiting { .. } => return true,
            Stage::Preempting { .. } => {
                self.record.preemptions = self.record.preemptions.saturating_add(1);
            }
            Stage::Running { .. } | Stage::Lost => {
                if self.delivered || std::mem::replace(&mut self.retried, true) {
                    return false;
                }
            }
        }
        self.stage = Stage::Waiting { since: now };
        // Nobody is serving it any more.
        self.record.node = None;
        self.record.dispatched_at = None;
        true
    }

    /// The final row.
    pub(super) fn end(
        mut self,
        outcome: Outcome,
        usage: Usage,
        failure: Option<WaitFailure>,
        now: UnixMs,
    ) -> CallRecord {
        if let Some(failure) = failure {
            self.state.send_replace(WaitState::Failed(failure));
        }
        self.record.outcome = outcome;
        self.record.finished_at = Some(now);
        self.record.tokens_in = usage.tokens_in;
        self.record.tokens_cached = usage.tokens_cached;
        self.record.tokens_out = usage.tokens_out;
        self.record
    }
}
