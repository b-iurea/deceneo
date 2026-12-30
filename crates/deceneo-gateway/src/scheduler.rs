//! The scheduler: one task that owns the queue of calls, the nodes and the
//! current configuration.
//!
//! Everything that can change a decision reaches it as a message: a new call,
//! what the agents say, what becomes of a call sent to a node, a request of
//! the operator, the passing of time. After each it asks the planner
//! ([`crate::routing::plan`]) what to do and does it. It never waits for a
//! client, an agent or the disk: it writes to agents with `try_send` and to
//! the store through a queue, and the channels it answers on never block.
//!
//! # A call and its ticket
//!
//! [`SchedulerHandle::submit`] puts a call in the queue and returns its
//! [`Ticket`], held by whoever serves the client (the proxy). From then on the
//! two talk only through it:
//!
//! 1. The scheduler tells where the call stands with a [`WaitState`]. `Go`
//!    means: send the call to this node now. That is an *attempt*, and has a
//!    number. The ticket holds the latest state, not a list of them: whoever
//!    looks late misses what has been replaced, and `Go` can be missed too.
//! 2. When the engine's answer begins, and before any of it is passed on, the
//!    proxy asks [`Ticket::deliver`]. `true`: the answer belongs to the
//!    client, the call will not be interrupted and will never be repeated.
//!    `false`: the call was taken back a moment before; nothing of the answer
//!    may be used. The scheduler settles preemption and first byte in the
//!    order they reach it, so exactly one of the two wins.
//! 3. `TakenBack` means that the attempt is not to go on, because of a
//!    preemption or because its node is gone. The proxy drops the connection
//!    to the node and says so with [`Ticket::release`]. It does the second
//!    also if it has no connection, because it had not even seen `Go`: the
//!    scheduler cannot tell, and until it hears that nothing is open a
//!    preempted call counts as running on the node. So that the answer is
//!    sure to come, `TakenBack` stays until then.
//! 4. `release` also reports a connection that failed before the answer
//!    began, an answer that ended there, or a llama-swap that got none from
//!    its engine, and [`Ticket::node_paused`] an error of the node (5xx) that
//!    may come from a llama-swap paused for a shutdown. The call goes back to
//!    the queue, in the place it had, once; the second time it fails with
//!    [`WaitFailure::NodeLost`], or with [`WaitFailure::NoAnswer`] if there
//!    was no answer. Either way the error is not for the client. A node that is
//!    not going down, and whose agent is connected, is taken at its word: any
//!    other error it gives is the answer.
//! 5. After `release` the next `Go` starts another attempt. There is never a
//!    second `Go` without a `release` (or a `node_paused` that returned
//!    `true`) in between. What the proxy says carries the number of the
//!    attempt: said twice, or late, it does not touch the next one.
//! 6. `Failed` is final. It can come after `deliver` too: the node is gone and
//!    the rest of the answer will never arrive.
//! 7. [`Ticket::finish`] says how the call ended, and
//!    [`Ticket::finish_refused`] that it ended with an error about the
//!    request. Dropping the ticket at any point is the same as saying that the
//!    client went away. Each frees the place on the node or in the queue.
//!
//! # Time in the queue
//!
//! Calls are served in order of first arrival, also after they come back to
//! the queue. What counts as waiting (expiry, model swap, promotion) is only
//! the time spent in the queue, not the time spent running on a node.
//!
//! # Nodes
//!
//! Only the connection an agent opened last is listened to. Losing it does
//! not end the calls running on the node, since the agent may just be
//! restarting: they are lost when the machine turns out to be down, that is
//! when the node becomes `Off`, comes back with another boot id, or fails to
//! wake with no agent connected. A node removed from the configuration has
//! its connection closed and is forgotten; the calls running on it go on, and
//! end with their connection to it. Its agent, like that of any node that is
//! not in the configuration, is sent away each time it comes, and the log says
//! so once until the configuration changes.
//!
//! Two things the planner is told differ from the state of the node. For
//! [`SchedulerOptions::reconnect_grace`] after the scheduler has closed a
//! connection, or has started with a session of the previous run still open,
//! the node is shown as `Waking`: it is up and its agent is about to connect
//! again. For [`SchedulerOptions::failure_pause`] after a call sent to it has
//! ended without an answer or before the end of it, because the connection
//! failed or the engine stopped, the node is shown as not ready, whatever its
//! agent reports meanwhile: llama-swap takes a moment to notice that an engine
//! is dead, and every call sent to it before then is lost. That would waste the
//! second chance of the call, if it has one, and empty the queue. Only a new
//! boot of the machine ends that time before.
//!
//! # What is recorded
//!
//! One row per call accepted in the queue: `Pending` at once, and its outcome
//! when it ends, whichever way. The scheduler writes both, so they cannot
//! disagree with what it did. Also every phase change of a node and its
//! sessions, from `Online` to the moment the machine is down; a session left
//! open by the previous run goes on if the node is heard of within
//! `unreachable_grace_s`, and is closed otherwise.
//!
//! # Stopping
//!
//! In three steps, each asked for by whoever stops the gateway:
//! [`SchedulerHandle::turn_away`] ends the calls that wait, also those that
//! come back to the queue later, and takes no new one, while the calls that
//! are running go on; [`SchedulerHandle::abandon`] ends these too;
//! [`SchedulerHandle::finish`] ends the scheduler. The calls ended here are
//! recorded as `GatewayRestarted`, and their clients are told why.

mod actor;
mod call;
mod commands;
mod node;
mod ticket;

use std::sync::Arc;
use std::time::Duration;

use deceneo_proto::{
    ClientId, Clock, ConfigError, GatewayConfig, ModelId, NodeId, SignedCommand, TrafficClass,
    UnixMs,
};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent_link::LinkEvent;
use crate::auth::AuthError;
use crate::routing::{Active, NodePhase, NodeView, Waiting};
use crate::store::{Store, StoreError};
use crate::wol::WakeSender;
use actor::{Actor, Request};
pub(crate) use commands::open as read_command;
#[cfg(test)]
pub(crate) use ticket::TicketMessage;
pub use ticket::{Release, Ticket, WaitFailure, WaitState};

/// Requests that may wait for the scheduler. It answers at once: a queue only
/// forms when many arrive together.
const REQUEST_QUEUE: usize = 256;
/// Events of the agent links that may wait. A link that finds it full waits.
const LINK_QUEUE: usize = 256;
/// Sessions looked at on start-up to find those left open. Every start closes
/// or adopts them all, so they are among the latest.
const RECENT_SESSIONS: usize = 1000;
/// How far ahead the end of a keep-awake may be, in milliseconds. The agents
/// count at most this much: more would be a promise that nobody keeps.
pub const MAX_KEEP_AWAKE_MS: i64 = 24 * 3600 * 1000;

/// Intervals of the scheduler that are not part of the policy.
#[derive(Debug, Clone)]
pub struct SchedulerOptions {
    /// How often timers are looked at when nothing happens, in real time.
    pub tick: Duration,
    /// How long a node whose connection was closed by the scheduler, or that
    /// was on when the previous run of the gateway ended, counts as about to be
    /// back. Longer than the longest wait of an agent between two attempts
    /// (`backoff_max_ms`, 30 s), or a node that is on is taken for one that is
    /// off, and another is woken in its place.
    pub reconnect_grace: Duration,
    /// How long a node gets no calls after one has ended there without an
    /// answer, or before the end of it.
    pub failure_pause: Duration,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            reconnect_grace: Duration::from_secs(35),
            failure_pause: Duration::from_secs(2),
        }
    }
}

/// What the scheduler uses of the outside world.
pub struct SchedulerDeps {
    pub store: Store,
    pub wake: Arc<dyn WakeSender>,
    pub clock: Arc<dyn Clock>,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the configuration is not valid: {0}")]
    Config(#[from] ConfigError),
    #[error("cannot read the open node sessions: {0}")]
    Store(#[from] StoreError),
}

/// A call to put in the queue.
#[derive(Debug, Clone)]
pub struct CallRequest {
    /// Unique, also across restarts: it names the call in the database.
    pub id: String,
    pub client: ClientId,
    /// The hash of the key it was made with: the call waits for as long as that
    /// is accepted.
    pub key_sha256: String,
    pub class: TrafficClass,
    pub model: ModelId,
    /// The model name the client asked for, for the record.
    pub requested: String,
    /// The path of the request, for the record.
    pub path: String,
    pub received_at: UnixMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubmitError {
    #[error("the queue is full")]
    QueueFull { retry_after_s: u64 },
    /// It was accepted a moment ago: the configuration has changed.
    #[error("the key of the call is not accepted")]
    KeyRefused(AuthError),
    #[error("the scheduler has stopped")]
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    #[error("no such node")]
    UnknownNode,
    #[error("the agent of the node is not connected")]
    NotConnected,
    /// The agent is not taking messages as fast as they are sent.
    #[error("the agent of the node has too many messages waiting")]
    Busy,
    #[error("the scheduler has stopped")]
    Stopped,
}

/// Why the configuration in force has not been replaced.
#[derive(Debug, thiserror::Error)]
pub enum ReplaceConfigError {
    #[error("the configuration is not valid: {0}")]
    Invalid(#[from] ConfigError),
    #[error("the scheduler has stopped")]
    Stopped,
}

/// The world as the planner sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub nodes: Vec<NodeView>,
    /// In order of arrival.
    pub waiting: Vec<Waiting>,
    pub active: Vec<Active>,
}

/// The way to the scheduler. The task ends when the last handle is dropped, or
/// when it is told to.
#[derive(Debug, Clone)]
pub struct SchedulerHandle {
    requests: mpsc::Sender<Request>,
    links: mpsc::Sender<LinkEvent>,
    config: watch::Receiver<Arc<GatewayConfig>>,
}

impl SchedulerHandle {
    /// Starts the scheduler on the current Tokio runtime.
    pub async fn start(
        config: GatewayConfig,
        deps: SchedulerDeps,
        options: SchedulerOptions,
    ) -> Result<Self, StartError> {
        config.validate()?;
        // Read here, not in the task, which never waits for the disk.
        let mut open_sessions = deps.store.node_sessions(RECENT_SESSIONS).await?;
        open_sessions.retain(|session| session.ended_at.is_none());

        let (requests, requests_rx) = mpsc::channel(REQUEST_QUEUE);
        let (links, links_rx) = mpsc::channel(LINK_QUEUE);
        let (config_tx, config_rx) = watch::channel(Arc::new(config));
        let actor = Actor::new(
            requests_rx,
            links_rx,
            config_tx,
            deps,
            options,
            open_sessions,
        );
        tokio::spawn(actor.run());
        Ok(Self {
            requests,
            links,
            config: config_rx,
        })
    }

    /// Puts a call in the queue. Giving up on this future is like dropping
    /// the ticket: if the call was accepted, it leaves the queue.
    pub async fn submit(&self, req: CallRequest) -> Result<Ticket, SubmitError> {
        self.ask(|reply| Request::Submit(req, reply))
            .await
            .unwrap_or(Err(SubmitError::Stopped))
    }

    /// Where the agent links send what happens on them.
    pub fn link_events(&self) -> mpsc::Sender<LinkEvent> {
        self.links.clone()
    }

    /// The configuration in force. It changes together with the one the
    /// planner uses.
    pub fn config(&self) -> watch::Receiver<Arc<GatewayConfig>> {
        self.config.clone()
    }

    /// Empty if the scheduler has stopped.
    pub async fn snapshot(&self) -> Snapshot {
        self.try_snapshot().await.unwrap_or_default()
    }

    /// `None` if the scheduler has stopped.
    pub async fn try_snapshot(&self) -> Option<Snapshot> {
        self.ask(Request::Snapshot).await
    }

    /// Waits for the scheduler to stop, for whatever reason.
    pub async fn stopped(&self) {
        self.requests.closed().await;
    }

    /// Takes no more calls and ends those that are waiting.
    pub async fn turn_away(&self) {
        let _ = self.ask(Request::TurnAway).await;
    }

    /// Ends the calls that are running too.
    pub async fn abandon(&self) {
        let _ = self.ask(Request::Abandon).await;
    }

    /// Ends the scheduler. When this returns it has let go of the store, and
    /// everything it had to record is in the queue of the store.
    pub async fn finish(&self) {
        let _ = self.ask(Request::Finish).await;
    }

    /// The operator wants the node up. Nothing happens if it is; if the
    /// machine turns out to be still shutting down, it is woken again once it
    /// is off, as long as `wake_timeout_s` has not passed.
    pub async fn wake(&self, node: &NodeId, reason: &str) -> Result<(), ControlError> {
        let (node, reason) = (node.clone(), reason.to_owned());
        self.control(|reply| Request::Wake {
            node,
            reason,
            reply,
        })
        .await
    }

    /// Asks the agent not to shut the node down before `until`, which must not be
    /// more than [`MAX_KEEP_AWAKE_MS`] from now. It replaces the request before
    /// it, and is repeated to the agent each time it connects. Answers with the
    /// phase of the node, which may be going off already.
    pub async fn keep_awake(
        &self,
        node: &NodeId,
        reason: &str,
        until: UnixMs,
    ) -> Result<NodePhase, ControlError> {
        let (node, reason) = (node.clone(), reason.to_owned());
        self.control(|reply| Request::KeepAwake {
            node,
            reason,
            until,
            reply,
        })
        .await
    }

    /// Takes back what [`keep_awake`](Self::keep_awake) has asked for, also from
    /// an agent that is not connected now, or only seems to be: it is told until
    /// it is known to have heard.
    pub async fn cancel_keep_awake(&self, node: &NodeId) -> Result<NodePhase, ControlError> {
        let node = node.clone();
        self.control(|reply| Request::CancelKeepAwake { node, reply })
            .await
    }

    /// Forwards a signed command as it is: checking it is up to the agent.
    pub async fn deliver(&self, node: &NodeId, cmd: SignedCommand) -> Result<(), ControlError> {
        let node = node.clone();
        self.control(|reply| Request::Deliver { node, cmd, reply })
            .await
    }

    /// Puts another configuration in force, for calls that are waiting too:
    /// those whose key it does not accept end.
    /// On an error nothing has changed.
    pub async fn replace_config(&self, cfg: GatewayConfig) -> Result<(), ReplaceConfigError> {
        cfg.validate()?;
        self.ask(|reply| Request::ReplaceConfig(Box::new(cfg), reply))
            .await
            .ok_or(ReplaceConfigError::Stopped)
    }

    async fn control<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<T, ControlError>>) -> Request,
    ) -> Result<T, ControlError> {
        self.ask(request)
            .await
            .unwrap_or(Err(ControlError::Stopped))
    }

    /// `None` if the scheduler has stopped.
    async fn ask<T>(&self, request: impl FnOnce(oneshot::Sender<T>) -> Request) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        self.requests.send(request(reply)).await.ok()?;
        answer.await.ok()
    }
}
