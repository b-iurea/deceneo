//! The proxy's end of a call: see the protocol in the documentation of
//! [`crate::scheduler`].

use deceneo_proto::NodeId;
use tokio::sync::{mpsc, oneshot, watch};

use crate::auth::AuthError;
use crate::routing::CallId;
use crate::store::Outcome;
use crate::usage::Usage;

/// Where a call stands. The ticket shows the latest state only: one that is
/// replaced before anybody looks is never seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitState {
    /// Waiting for its turn, or for a place on a node.
    Queued,
    /// A node that can serve it is being woken.
    Waking,
    /// A node is up, but its llama-swap does not answer yet.
    AgentConnected,
    /// Its model is being loaded for a call that came first.
    Loading,
    /// Send it to the node now.
    Go {
        /// Counts the times the call has been sent, from 1.
        attempt: u64,
        node: NodeId,
        /// Where llama-swap listens on the node.
        base_url: String,
        /// The node has the model loaded; if not, the answer has to wait for
        /// that too.
        loaded: bool,
    },
    /// That attempt is not to go on. To be answered with [`Ticket::release`],
    /// also by who never saw its `Go` and has sent nothing: the state stays
    /// until the answer arrives, and so does the call's place on the node.
    TakenBack { attempt: u64 },
    /// It will not be served. Final.
    Failed(WaitFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitFailure {
    /// It has waited as long as its class may.
    Expired,
    /// No node can serve it; `reason` is the planner's word for why.
    Unservable { reason: &'static str },
    /// Its node went away: for the second time, or after part of the answer
    /// had been delivered.
    NodeLost,
    /// The engine stopped before it could answer, and the call has had its
    /// second chance.
    NoAnswer,
    /// The configuration has changed, and its key is no longer accepted.
    KeyRefused(AuthError),
    /// The gateway is stopping.
    Stopping,
}

/// Why an attempt ended before the answer began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    /// The scheduler took the call back.
    TakenBack,
    /// The connection to the node could not be made or broke.
    ConnectionFailed,
    /// The node ended the answer before any of it had come, or said that its
    /// engine gave none.
    NoAnswer,
}

/// The numbers are those of the attempt a message is about: what is said of
/// one that is over must not be taken for the next.
#[derive(Debug)]
pub(crate) enum TicketMessage {
    Deliver(u64, oneshot::Sender<bool>),
    NodePaused(u64, oneshot::Sender<bool>),
    Released(u64, Release),
    Finished(Outcome, Usage),
    Refused(Usage),
}

/// One call accepted by the scheduler. Dropping it withdraws the call.
#[derive(Debug)]
pub struct Ticket {
    pub events: watch::Receiver<WaitState>,
    call: CallId,
    /// The latest one heard of.
    attempt: u64,
    scheduler: mpsc::UnboundedSender<(CallId, TicketMessage)>,
    finished: bool,
}

impl Ticket {
    pub(crate) fn new(
        call: CallId,
        events: watch::Receiver<WaitState>,
        scheduler: mpsc::UnboundedSender<(CallId, TicketMessage)>,
    ) -> Self {
        Self {
            events,
            call,
            attempt: 0,
            scheduler,
            finished: false,
        }
    }

    /// Waits for a state that has not been returned yet. States that follow
    /// each other quickly may be skipped, `Go` among them. `TakenBack` and
    /// `Failed` never are: nothing replaces the first until it is answered,
    /// nor the second at all. `None`: the scheduler has stopped. Safe to give
    /// up on and call again.
    pub async fn next(&mut self) -> Option<WaitState> {
        self.events.changed().await.ok()?;
        let state = self.events.borrow_and_update().clone();
        if let WaitState::Go { attempt, .. } | WaitState::TakenBack { attempt } = state {
            self.attempt = attempt;
        }
        Some(state)
    }

    /// Asks for the right to pass the answer on to the client. `true` is
    /// final: from here on the call is neither interrupted nor repeated.
    /// `false`: it has been taken back.
    pub async fn deliver(&self) -> bool {
        self.ask(TicketMessage::Deliver).await
    }

    /// The node has refused the call with an error of its own (5xx). `true`:
    /// it is on its way down, or its agent is not connected and it may be, and
    /// its answer is not for the client. The attempt is over, as after
    /// [`Self::release`]; what becomes of the call is in the next state.
    /// `false`: the answer is the engine's own.
    pub async fn node_paused(&self) -> bool {
        self.ask(TicketMessage::NodePaused).await
    }

    /// The attempt is over, with nothing delivered, and the connection to the
    /// node, if there was one, has been dropped. Saying it again does nothing.
    pub fn release(&self, why: Release) {
        self.send(TicketMessage::Released(self.attempt, why));
    }

    /// The call is over. Only the first time counts.
    pub fn finish(&mut self, outcome: Outcome, usage: Usage) {
        if !std::mem::replace(&mut self.finished, true) {
            self.send(TicketMessage::Finished(outcome, usage));
        }
    }

    /// The call is over, and the client has been given an error of the engine
    /// about the request in its stream. The answer is cut like any other; the
    /// engine is well, and its node goes on getting calls.
    pub fn finish_refused(&mut self, usage: Usage) {
        if !std::mem::replace(&mut self.finished, true) {
            self.send(TicketMessage::Refused(usage));
        }
    }

    async fn ask(&self, message: impl FnOnce(u64, oneshot::Sender<bool>) -> TicketMessage) -> bool {
        let (reply, answer) = oneshot::channel();
        self.send(message(self.attempt, reply));
        // No answer: the scheduler has stopped, and nothing is granted.
        answer.await.unwrap_or(false)
    }

    fn send(&self, message: TicketMessage) {
        // The scheduler may have stopped: there is nobody to tell.
        let _ = self.scheduler.send((self.call, message));
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.finish(Outcome::ClientGone, Usage::default());
    }
}
